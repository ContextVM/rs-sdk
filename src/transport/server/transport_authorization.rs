//! CEP-75 transport key authorization, server side.
//!
//! Holds the opt-in configuration, the transport key binding store, and the
//! per-message decision the event loop takes before any access check. Wire
//! handling and event verification live in [`crate::core::authorization`].

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use futures::future::{BoxFuture, FutureExt};
use lru::LruCache;
use nostr_sdk::prelude::*;
use sha2::{Digest, Sha256};

use super::LOG_TARGET;
use crate::core::authorization::{
    parse_authorization_tag, verify_authorization_event, AuthorizationMode,
    AuthorizationRejectionReason, AuthorizationVerificationError, AuthorizationVerificationParams,
    VerifiedAuthorization, AUTHORIZATION_FRESHNESS_WINDOW_SECS,
    DEFAULT_AUTHORIZATION_MAX_LIFETIME_SECS,
};
use crate::core::constants::DEFAULT_LRU_SIZE;
use crate::core::types::{JsonRpcMessage, JsonRpcNotification};

/// Default cap on transport key bindings kept in memory.
pub const DEFAULT_MAX_AUTHORIZATION_BINDINGS: usize = 10_000;
/// Default `-32044` replies allowed per transport key per minute.
pub const DEFAULT_REJECTION_REPLIES_PER_KEY_PER_MINUTE: u32 = 10;
/// Default `-32044` replies allowed across all transport keys per minute.
pub const DEFAULT_REJECTION_REPLIES_PER_MINUTE: u32 = 600;

const REJECTION_WINDOW: Duration = Duration::from_secs(60);
const MAX_TRACKED_REJECTION_KEYS: usize = 10_000;

/// Decides whether a request needs a user identity.
type RequiresAuthorization = Arc<dyn Fn(&JsonRpcMessage) -> bool + Send + Sync>;
/// Recognizes a transport key that is itself an identity the server serves.
type DirectIdentity = Arc<dyn Fn(PublicKey) -> BoxFuture<'static, bool> + Send + Sync>;

/// CEP-75 configuration of a server transport. Set it with
/// [`NostrServerTransportConfig::with_authorization`](super::NostrServerTransportConfig::with_authorization).
///
/// With it, the server verifies `authorization` tags, binds transport keys to
/// user identities and writes `params._meta.authPubkey`. Pubkey allowlists then
/// list user identities rather than transport keys.
#[derive(Clone)]
#[non_exhaustive]
pub struct TransportAuthorizationConfig {
    /// In `Required` mode, requests from a transport key with no identity get
    /// `-32044`. In `Optional` mode authorization is accepted, never demanded.
    pub mode: AuthorizationMode,
    /// Longest accepted lifetime (`exp - created_at`) in seconds. `None` means
    /// 86400, and no `authorization_max_lifetime` tag is advertised.
    pub max_lifetime_secs: Option<u64>,
    /// Cap on bindings kept in memory. Eviction acts like a server restart.
    pub max_bindings: usize,
    /// `-32044` replies allowed per transport key per minute. Requests over
    /// budget are still rejected, but silently.
    pub rejection_replies_per_key_per_minute: u32,
    /// `-32044` replies allowed per minute across all transport keys.
    pub rejection_replies_per_minute: u32,
    requires_authorization: Option<RequiresAuthorization>,
    direct_identity: Option<DirectIdentity>,
}

impl fmt::Debug for TransportAuthorizationConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransportAuthorizationConfig")
            .field("mode", &self.mode)
            .field("max_lifetime_secs", &self.max_lifetime_secs)
            .field("max_bindings", &self.max_bindings)
            .field(
                "rejection_replies_per_key_per_minute",
                &self.rejection_replies_per_key_per_minute,
            )
            .field(
                "rejection_replies_per_minute",
                &self.rejection_replies_per_minute,
            )
            .field(
                "requires_authorization",
                &self.requires_authorization.is_some(),
            )
            .field("direct_identity", &self.direct_identity.is_some())
            .finish()
    }
}

impl TransportAuthorizationConfig {
    /// A configuration with default limits.
    pub fn new(mode: AuthorizationMode) -> Self {
        Self {
            mode,
            max_lifetime_secs: None,
            max_bindings: DEFAULT_MAX_AUTHORIZATION_BINDINGS,
            rejection_replies_per_key_per_minute: DEFAULT_REJECTION_REPLIES_PER_KEY_PER_MINUTE,
            rejection_replies_per_minute: DEFAULT_REJECTION_REPLIES_PER_MINUTE,
            requires_authorization: None,
            direct_identity: None,
        }
    }

    /// Set the longest accepted authorization lifetime, in seconds, and
    /// advertise it. Zero restores the default.
    pub fn with_max_lifetime_secs(mut self, secs: u64) -> Self {
        self.max_lifetime_secs = (secs > 0).then_some(secs);
        self
    }

    /// Set the cap on bindings kept in memory.
    pub fn with_max_bindings(mut self, max: usize) -> Self {
        self.max_bindings = max;
        self
    }

    /// Set the `-32044` reply budgets, per transport key and in total.
    pub fn with_rejection_reply_limits(mut self, per_key: u32, total: u32) -> Self {
        self.rejection_replies_per_key_per_minute = per_key;
        self.rejection_replies_per_minute = total;
        self
    }

    /// In `Required` mode, decide which requests need an identity. The default
    /// is every request, `initialize` included.
    pub fn with_requires_authorization(
        mut self,
        requires: impl Fn(&JsonRpcMessage) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.requires_authorization = Some(Arc::new(requires));
        self
    }

    /// Decide whether an unbound transport key is itself a known user identity
    /// (a CEP-75 direct identity). The answer must come from server state, never
    /// from the key's behaviour. The default is membership in
    /// `allowed_public_keys`; with an empty allowlist no key qualifies.
    ///
    /// The future is awaited on the inbound event loop, once per message from an
    /// unbound key, so it delays all other traffic: keep it fast or cached.
    pub fn with_direct_identity<F, Fut>(mut self, recognize: F) -> Self
    where
        F: Fn(PublicKey) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = bool> + Send + 'static,
    {
        self.direct_identity = Some(Arc::new(move |pubkey| recognize(pubkey).boxed()));
        self
    }
}

/// A binding record. Kept after expiry or ending, until evicted, so the key
/// cannot be rebound to a second identity.
struct Binding {
    identity: PublicKey,
    expires_at: u64,
    created_at: u64,
    ended: bool,
}

/// What a notification can refer back to in an operation accepted earlier.
///
/// Holds a digest: tokens and ids are client-chosen and of any size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum OperationRef {
    /// A progress token.
    Token([u8; 32]),
    /// A JSON-RPC request id.
    Request([u8; 32]),
}

impl OperationRef {
    pub(crate) fn token(token: &str) -> Self {
        Self::Token(Sha256::digest(token).into())
    }

    pub(crate) fn request(id: &serde_json::Value) -> Self {
        Self::Request(Sha256::digest(id.to_string()).into())
    }
}

/// Whether a notification carries a transfer or stream frame. Those are routed
/// by `params.cvm` whatever the method says.
pub(crate) fn carries_frame(notification: &JsonRpcNotification) -> bool {
    notification
        .params
        .as_ref()
        .is_some_and(|params| params.get("cvm").is_some())
}

struct ReplyWindow {
    started: Instant,
    count: u32,
}

impl ReplyWindow {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            count: 0,
        }
    }

    fn roll(&mut self, now: Instant) {
        if now.saturating_duration_since(self.started) >= REJECTION_WINDOW {
            *self = Self::new(now);
        }
    }
}

struct State {
    bindings: LruCache<PublicKey, Binding>,
    /// Transport keys whose binding the server ended, with the newest
    /// `created_at` that must no longer be accepted. Outside the LRU so that
    /// eviction cannot lift an end.
    ended: HashMap<PublicKey, u64>,
    /// The identity each operation was accepted under.
    operations: LruCache<(PublicKey, OperationRef), Option<PublicKey>>,
    replies_by_key: LruCache<PublicKey, ReplyWindow>,
    replies: ReplyWindow,
}

fn lru<K: std::hash::Hash + Eq, V>(capacity: usize) -> LruCache<K, V> {
    LruCache::new(NonZeroUsize::new(capacity).unwrap_or(NonZeroUsize::MIN))
}

/// Whether an end at `cutoff` can still matter: an older event is stale anyway.
fn still_relevant(cutoff: u64, now: u64) -> bool {
    cutoff.saturating_add(AUTHORIZATION_FRESHNESS_WINDOW_SECS) >= now
}

impl State {
    fn valid_identity(&mut self, transport: &PublicKey, now: u64) -> Option<PublicKey> {
        self.bindings
            .get(transport)
            .filter(|b| !b.ended && b.expires_at > now)
            .map(|b| b.identity)
    }

    /// Creates or renews a binding from a verified authorization.
    fn bind(
        &mut self,
        transport: PublicKey,
        verified: &VerifiedAuthorization,
        now: u64,
    ) -> Result<(), &'static str> {
        let created_at = verified.created_at.as_secs();
        // Covers the ended event itself, every earlier renewal and anything
        // pre-signed up to the moment of the end.
        if self
            .ended
            .get(&transport)
            .is_some_and(|cutoff| still_relevant(*cutoff, now) && created_at <= *cutoff)
        {
            return Err("authorization was ended by the server");
        }
        if let Some(existing) = self.bindings.get(&transport) {
            if existing.identity != verified.identity {
                return Err("transport key is bound to a different identity");
            }
            // A late redelivery of an older event must not undo a renewal.
            if !existing.ended && existing.expires_at > now && existing.created_at > created_at {
                return Ok(());
            }
        }
        self.bindings.put(
            transport,
            Binding {
                identity: verified.identity,
                expires_at: verified.expires_at.as_secs(),
                created_at,
                ended: false,
            },
        );
        Ok(())
    }

    fn end(&mut self, transport: &PublicKey, now: u64) -> bool {
        let Some(binding) = self.bindings.peek_mut(transport) else {
            return false;
        };
        if binding.ended || binding.expires_at <= now {
            return false;
        }
        binding.ended = true;
        let cutoff = now.max(binding.created_at);
        self.ended.retain(|_, c| still_relevant(*c, now));
        self.ended.insert(*transport, cutoff);
        true
    }
}

/// Outcome of evaluating one inbound message.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    /// Continue, under this identity if any.
    Accept(Option<PublicKey>),
    /// Answer the request with `-32044` and do not dispatch it.
    Reject(AuthorizationRejectionReason),
    /// Ignore the notification.
    Drop,
}

/// The server's CEP-75 state, shared by the event loop and the handles.
pub(crate) struct TransportAuthorization {
    config: TransportAuthorizationConfig,
    allowed_public_keys: Vec<String>,
    state: Mutex<State>,
}

impl TransportAuthorization {
    pub(crate) fn new(
        config: TransportAuthorizationConfig,
        allowed_public_keys: Vec<String>,
    ) -> Self {
        let state = State {
            bindings: lru(config.max_bindings),
            ended: HashMap::new(),
            operations: lru(DEFAULT_LRU_SIZE),
            replies_by_key: lru(MAX_TRACKED_REJECTION_KEYS),
            replies: ReplyWindow::new(Instant::now()),
        };
        Self {
            config,
            allowed_public_keys,
            state: Mutex::new(state),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The longest accepted lifetime, in seconds.
    pub(crate) fn max_lifetime_secs(&self) -> u64 {
        self.config
            .max_lifetime_secs
            .unwrap_or(DEFAULT_AUTHORIZATION_MAX_LIFETIME_SECS)
    }

    /// Evaluates a message signed by `transport`. `accepted` is set for a
    /// notification that belongs to an operation accepted earlier, and holds
    /// the identity it was accepted under.
    pub(crate) async fn evaluate(
        &self,
        server: PublicKey,
        transport: PublicKey,
        event_tags: &[Tag],
        message: &JsonRpcMessage,
        accepted: Option<Option<PublicKey>>,
    ) -> Decision {
        // Only requests may create or renew a binding; elsewhere the tag is ignored.
        if let JsonRpcMessage::Request(_) = message {
            match self.present(server, transport, event_tags, Timestamp::now()) {
                Ok(None) => {}
                Ok(identity) => return Decision::Accept(identity),
                Err(error) => {
                    tracing::warn!(
                        target: LOG_TARGET,
                        transport_pubkey = %transport.to_hex(),
                        error = %error,
                        "Rejected CEP-75 authorization"
                    );
                    return Decision::Reject(AuthorizationRejectionReason::Invalid);
                }
            }
        }

        if let (JsonRpcMessage::Notification(_), Some(identity)) = (message, accepted) {
            return Decision::Accept(identity);
        }

        let bound = self
            .lock()
            .valid_identity(&transport, Timestamp::now().as_secs());
        if let Some(identity) = bound {
            return Decision::Accept(Some(identity));
        }
        if self.is_direct_identity(transport).await {
            return Decision::Accept(Some(transport));
        }
        if self.config.mode == AuthorizationMode::Optional {
            return Decision::Accept(None);
        }

        match message {
            JsonRpcMessage::Request(_) if self.requires_authorization(message) => {
                Decision::Reject(AuthorizationRejectionReason::Missing)
            }
            // Only `initialized` acts for no user, unless it is a frame in disguise.
            JsonRpcMessage::Notification(n)
                if n.method != "notifications/initialized" || carries_frame(n) =>
            {
                Decision::Drop
            }
            _ => Decision::Accept(None),
        }
    }

    /// Verifies the `authorization` tag, if there is one, and binds. An error
    /// leaves any existing binding unchanged.
    fn present(
        &self,
        server: PublicKey,
        transport: PublicKey,
        event_tags: &[Tag],
        now: Timestamp,
    ) -> Result<Option<PublicKey>, String> {
        let describe = |e: AuthorizationVerificationError| e.to_string();
        let tags = Tags::from_list(event_tags.to_vec());
        let Some(event) = parse_authorization_tag(&tags).map_err(describe)? else {
            return Ok(None);
        };
        let params = AuthorizationVerificationParams {
            server_pubkey: server,
            transport_pubkey: transport,
            now,
            max_lifetime_secs: self.max_lifetime_secs(),
        };
        let verified = verify_authorization_event(&event, &params).map_err(describe)?;
        self.lock().bind(transport, &verified, now.as_secs())?;
        tracing::debug!(
            target: LOG_TARGET,
            transport_pubkey = %transport.to_hex(),
            identity = %verified.identity.to_hex(),
            expires_at = verified.expires_at.as_secs(),
            "Bound transport key to identity"
        );
        Ok(Some(verified.identity))
    }

    async fn is_direct_identity(&self, transport: PublicKey) -> bool {
        let Some(recognize) = &self.config.direct_identity else {
            return self.allowed_public_keys.contains(&transport.to_hex());
        };
        AssertUnwindSafe(async { recognize(transport).await })
            .catch_unwind()
            .await
            .unwrap_or_else(|_| {
                tracing::error!(target: LOG_TARGET, "Direct identity recognizer panicked");
                false
            })
    }

    fn requires_authorization(&self, message: &JsonRpcMessage) -> bool {
        match &self.config.requires_authorization {
            None => true,
            Some(requires) => std::panic::catch_unwind(AssertUnwindSafe(|| requires(message)))
                .unwrap_or_else(|_| {
                    tracing::error!(target: LOG_TARGET, "requires_authorization panicked");
                    true
                }),
        }
    }

    /// Whether a reassembled request needs an identity it does not have. It
    /// never went through [`Self::evaluate`] as a request.
    pub(crate) fn lacks_identity(
        &self,
        message: &JsonRpcMessage,
        identity: Option<PublicKey>,
    ) -> bool {
        identity.is_none()
            && self.config.mode == AuthorizationMode::Required
            && matches!(message, JsonRpcMessage::Request(_))
            && self.requires_authorization(message)
    }

    /// Records the identity an operation was accepted under.
    pub(crate) fn record_operation(
        &self,
        transport: PublicKey,
        operation: OperationRef,
        identity: Option<PublicKey>,
    ) {
        self.lock().operations.put((transport, operation), identity);
    }

    /// The identity recorded for an operation. The caller checks that the
    /// operation is still in flight.
    pub(crate) fn operation_identity(
        &self,
        transport: PublicKey,
        operation: OperationRef,
    ) -> Option<Option<PublicKey>> {
        self.lock().operations.get(&(transport, operation)).copied()
    }

    /// Whether a `-32044` reply to this key fits the budget; consumes one unit.
    pub(crate) fn allow_rejection_reply(&self, transport: PublicKey) -> bool {
        let now = Instant::now();
        let mut state = self.lock();
        let State {
            replies_by_key,
            replies,
            ..
        } = &mut *state;
        replies.roll(now);
        let per_key = replies_by_key.get_or_insert_mut(transport, || ReplyWindow::new(now));
        per_key.roll(now);
        if per_key.count >= self.config.rejection_replies_per_key_per_minute
            || replies.count >= self.config.rejection_replies_per_minute
        {
            return false;
        }
        per_key.count += 1;
        replies.count += 1;
        true
    }

    pub(crate) fn clear(&self) {
        let mut state = self.lock();
        state.bindings.clear();
        state.ended.clear();
        state.operations.clear();
        state.replies_by_key.clear();
    }
}

/// Manages a running server's CEP-75 bindings. Cheap to clone, and usable after
/// the transport has moved into a worker. Obtain it from
/// [`NostrServerTransport::authorization_handle`](super::NostrServerTransport::authorization_handle).
#[derive(Clone)]
pub struct TransportAuthorizationHandle(pub(crate) Arc<TransportAuthorization>);

impl fmt::Debug for TransportAuthorizationHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransportAuthorizationHandle")
            .finish_non_exhaustive()
    }
}

impl TransportAuthorizationHandle {
    /// The identity a transport key is currently bound to. Direct identities
    /// have no binding and give `None`.
    pub fn bound_identity(&self, transport: &PublicKey) -> Option<PublicKey> {
        self.0
            .lock()
            .valid_identity(transport, Timestamp::now().as_secs())
    }

    /// Ends a transport key's binding before it expires, for example on logout.
    /// No authorization event signed up to now can restore it; a newer one can.
    /// Returns `true` when a binding was ended.
    ///
    /// Requests already accepted keep running under the identity. A key that is
    /// also a direct identity stays one.
    pub fn end_binding(&self, transport: &PublicKey) -> bool {
        self.0.lock().end(transport, Timestamp::now().as_secs())
    }

    /// Ends every binding that acts for an identity, for example when a user is
    /// removed, and returns the transport keys concerned.
    ///
    /// A client can authorize again with a newly signed event: to keep a user
    /// out, also remove them from the application's own access rules.
    pub fn end_bindings_for_identity(&self, identity: &PublicKey) -> Vec<PublicKey> {
        let now = Timestamp::now().as_secs();
        let mut state = self.0.lock();
        let keys: Vec<PublicKey> = state
            .bindings
            .iter()
            .filter(|(_, b)| b.identity == *identity)
            .map(|(k, _)| *k)
            .collect();
        keys.into_iter().filter(|key| state.end(key, now)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_765_300_000;

    fn key() -> PublicKey {
        Keys::generate().public_key()
    }

    fn gate(config: TransportAuthorizationConfig) -> TransportAuthorization {
        TransportAuthorization::new(config, Vec::new())
    }

    fn verified(identity: PublicKey, created_at: u64, lifetime: u64) -> VerifiedAuthorization {
        VerifiedAuthorization {
            identity,
            created_at: Timestamp::from(created_at),
            expires_at: Timestamp::from(created_at + lifetime),
            event_id: EventId::all_zeros(),
        }
    }

    fn required() -> TransportAuthorizationConfig {
        TransportAuthorizationConfig::new(AuthorizationMode::Required)
    }

    #[test]
    fn binding_renews_expires_and_keeps_its_identity() {
        let gate = gate(required());
        let mut state = gate.lock();
        let (transport, identity, other) = (key(), key(), key());
        state
            .bind(transport, &verified(identity, NOW, 100), NOW)
            .unwrap();
        state
            .bind(transport, &verified(identity, NOW + 10, 200), NOW + 10)
            .unwrap();
        // The older event redelivered does not shorten the renewal.
        state
            .bind(transport, &verified(identity, NOW, 100), NOW + 20)
            .unwrap();
        assert_eq!(state.valid_identity(&transport, NOW + 209), Some(identity));
        assert_eq!(state.valid_identity(&transport, NOW + 210), None);
        // Still on record after expiry.
        assert!(state
            .bind(transport, &verified(other, NOW + 300, 100), NOW + 300)
            .is_err());
    }

    #[test]
    fn ending_blocks_every_earlier_event_even_after_eviction() {
        let gate = gate(required().with_max_bindings(1));
        let mut state = gate.lock();
        let (transport, identity) = (key(), key());
        state
            .bind(transport, &verified(identity, NOW, 1000), NOW)
            .unwrap();
        assert!(state.end(&transport, NOW + 5));
        assert!(!state.end(&transport, NOW + 5));
        assert_eq!(state.valid_identity(&transport, NOW + 5), None);

        state
            .bind(key(), &verified(identity, NOW + 6, 100), NOW + 6)
            .unwrap();
        assert!(state.bindings.peek(&transport).is_none());

        for created_at in [NOW - 10, NOW, NOW + 5] {
            assert!(state
                .bind(transport, &verified(identity, created_at, 1000), NOW + 7)
                .is_err());
        }
        state
            .bind(transport, &verified(identity, NOW + 6, 1000), NOW + 7)
            .unwrap();
    }

    #[test]
    fn ending_an_identity_ends_only_its_bindings() {
        let handle = TransportAuthorizationHandle(Arc::new(gate(required())));
        let (a, b, c, identity, other) = (key(), key(), key(), key(), key());
        let now = Timestamp::now().as_secs();
        for (transport, who) in [(a, identity), (b, identity), (c, other)] {
            handle
                .0
                .lock()
                .bind(transport, &verified(who, now, 1000), now)
                .unwrap();
        }
        let mut ended = handle.end_bindings_for_identity(&identity);
        ended.sort();
        let mut expected = vec![a, b];
        expected.sort();
        assert_eq!(ended, expected);
        assert_eq!(handle.bound_identity(&a), None);
        assert_eq!(handle.bound_identity(&c), Some(other));
        assert!(!handle.end_binding(&a));
    }

    #[test]
    fn rejection_replies_are_limited_per_key_and_in_total() {
        let gate = gate(required().with_rejection_reply_limits(2, 3));
        let (a, b) = (key(), key());
        assert!(gate.allow_rejection_reply(a));
        assert!(gate.allow_rejection_reply(a));
        assert!(!gate.allow_rejection_reply(a));
        assert!(gate.allow_rejection_reply(b));
        assert!(!gate.allow_rejection_reply(b));
    }

    fn message(value: serde_json::Value) -> JsonRpcMessage {
        serde_json::from_value(value).unwrap()
    }

    async fn decide(gate: &TransportAuthorization, raw: serde_json::Value) -> Decision {
        gate.evaluate(key(), key(), &[], &message(raw), None).await
    }

    #[tokio::test]
    async fn decides_for_unauthorized_keys_by_mode_and_message() {
        use serde_json::json;
        let request = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
        let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        let progress = json!({ "jsonrpc": "2.0", "method": "notifications/progress" });

        let strict = gate(required());
        assert_eq!(
            decide(&strict, request.clone()).await,
            Decision::Reject(AuthorizationRejectionReason::Missing)
        );
        assert_eq!(decide(&strict, initialized).await, Decision::Accept(None));
        assert_eq!(decide(&strict, progress.clone()).await, Decision::Drop);

        let lenient = gate(TransportAuthorizationConfig::new(
            AuthorizationMode::Optional,
        ));
        assert_eq!(
            decide(&lenient, request.clone()).await,
            Decision::Accept(None)
        );
        assert_eq!(decide(&lenient, progress).await, Decision::Accept(None));

        let selective =
            gate(required().with_requires_authorization(|m| m.method() != Some("ping")));
        assert_eq!(
            decide(&selective, request.clone()).await,
            Decision::Accept(None)
        );

        let panicking = gate(required().with_requires_authorization(|_| panic!("boom")));
        assert_eq!(
            decide(&panicking, request).await,
            Decision::Reject(AuthorizationRejectionReason::Missing)
        );
    }

    #[tokio::test]
    async fn recognizes_direct_identities() {
        use serde_json::json;
        let request = message(json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }));
        let user = key();
        let accept = Decision::Accept(Some(user));

        let listed = TransportAuthorization::new(required(), vec![user.to_hex()]);
        let custom = gate(required().with_direct_identity(move |k| async move { k == user }));
        for gate in [&listed, &custom] {
            assert_eq!(
                gate.evaluate(key(), user, &[], &request, None).await,
                accept
            );
        }

        // A custom recognizer replaces the allowlist default.
        let overridden = TransportAuthorization::new(
            required().with_direct_identity(|_| async { false }),
            vec![user.to_hex()],
        );
        assert_eq!(
            overridden.evaluate(key(), user, &[], &request, None).await,
            Decision::Reject(AuthorizationRejectionReason::Missing)
        );
    }
}
