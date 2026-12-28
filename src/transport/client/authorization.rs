//! CEP-75 transport key authorization, client side.
//!
//! Holds the opt-in configuration, the signer round shared by concurrent
//! requests, the single retry after `-32044 Authorization Required`, and the
//! internal `ping` that presents the authorization. Wire handling lives in
//! [`crate::core::authorization`].
//!
//! The authorization rides on a `ping` rather than on the rejected request, so
//! waiting requests never queue behind a slow tool call and fragmented (CEP-22)
//! requests, whose frames cannot carry the tag, need no special case.

use std::borrow::Cow;
use std::fmt;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use lru::LruCache;
use nostr_sdk::prelude::*;
use nostr_sdk::signer::SignerError;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use super::correlation_store::PendingRequest;
use super::{ClientSendParts, LOG_TARGET};
use crate::core::authorization::{
    authorization_tag, build_authorization_event, matches_authorization_request,
    parse_authorization_max_lifetime, parse_authorization_required, parse_authorization_support,
    AuthorizationMode, AUTHORIZATION_FRESHNESS_WINDOW_SECS,
    DEFAULT_AUTHORIZATION_MAX_LIFETIME_SECS,
};
use crate::core::constants::{CTXVM_MESSAGES_KIND, DEFAULT_LRU_SIZE};
use crate::core::error::{Error, Result};
use crate::core::serializers::get_tag_value;
use crate::core::types::{JsonRpcMessage, JsonRpcRequest};
use crate::payments::client_payments::ClientPaymentsEngine;
use crate::transport::base::BaseTransport;

/// Lifetime, in seconds, a client requests when none is configured.
pub const DEFAULT_CLIENT_AUTHORIZATION_LIFETIME_SECS: u64 = 3600;

/// How long a signer failure other than a refusal pauses further prompts.
const FAILURE_PAUSE: Duration = Duration::from_secs(30);

/// An answer later than this could not be presented anyway.
const SIGNER_TIMEOUT: Duration = Duration::from_secs(AUTHORIZATION_FRESHNESS_WINDOW_SECS);

const CANCELLED_METHOD: &str = "notifications/cancelled";

/// What the signer prompt's description can be built from.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct AuthorizationDescriptionContext<'a> {
    /// The server the authorization is for.
    pub server_pubkey: PublicKey,
    /// The server's self-declared name, if it has sent one. Untrusted.
    pub server_name: Option<&'a str>,
    /// When the requested authorization expires.
    pub expires_at: Timestamp,
}

type Describe = Arc<dyn Fn(&AuthorizationDescriptionContext<'_>) -> String + Send + Sync>;
type IsDecline = Arc<dyn Fn(&SignerError) -> bool + Send + Sync>;

/// CEP-75 configuration of a client transport. Set it with
/// [`NostrClientTransportConfig::with_authorization`](super::NostrClientTransportConfig::with_authorization).
///
/// With it, the transport answers `-32044 Authorization Required` by asking the
/// identity signer to authorize the transport key, presents the result on an
/// internal `ping`, and retries the rejected request once.
#[derive(Clone)]
#[non_exhaustive]
pub struct ClientAuthorizationConfig {
    /// The user's identity signer (local keys, NIP-46, ...). It only signs
    /// kind `27519` events; the transport key signs the traffic.
    pub signer: Arc<dyn NostrSigner>,
    /// The identity expected to sign. Defaults to the signer's public key,
    /// read once. A transport never changes identity afterwards.
    pub identity_pubkey: Option<PublicKey>,
    /// Requested lifetime in seconds, capped by the server's maximum.
    pub lifetime_secs: u64,
    /// Authorize before the first request instead of waiting for `-32044`.
    pub proactive: bool,
    /// Allow the authorization to travel unencrypted, which publishes the link
    /// between identity and transport key. Only set this with the user's consent.
    pub allow_plaintext: bool,
    describe: Option<Describe>,
    is_decline: Option<IsDecline>,
}

impl fmt::Debug for ClientAuthorizationConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientAuthorizationConfig")
            .field("identity_pubkey", &self.identity_pubkey)
            .field("lifetime_secs", &self.lifetime_secs)
            .field("proactive", &self.proactive)
            .field("allow_plaintext", &self.allow_plaintext)
            .finish_non_exhaustive()
    }
}

impl ClientAuthorizationConfig {
    /// A configuration that asks `signer` when a server requires authorization.
    pub fn new(signer: impl IntoNostrSigner) -> Self {
        Self {
            signer: signer.into_nostr_signer(),
            identity_pubkey: None,
            lifetime_secs: DEFAULT_CLIENT_AUTHORIZATION_LIFETIME_SECS,
            proactive: false,
            allow_plaintext: false,
            describe: None,
            is_decline: None,
        }
    }

    /// Set the identity expected to sign.
    pub fn with_identity_pubkey(mut self, pubkey: PublicKey) -> Self {
        self.identity_pubkey = Some(pubkey);
        self
    }

    /// Set the requested lifetime, in seconds.
    pub fn with_lifetime_secs(mut self, secs: u64) -> Self {
        self.lifetime_secs = secs;
        self
    }

    /// Authorize before the first request.
    pub fn with_proactive(mut self, proactive: bool) -> Self {
        self.proactive = proactive;
        self
    }

    /// Allow unencrypted presentation. Only with the user's consent.
    pub fn with_allow_plaintext(mut self, allow: bool) -> Self {
        self.allow_plaintext = allow;
        self
    }

    /// Build the human-readable `content` the user's signer shows.
    pub fn with_describe(
        mut self,
        describe: impl Fn(&AuthorizationDescriptionContext<'_>) -> String + Send + Sync + 'static,
    ) -> Self {
        self.describe = Some(Arc::new(describe));
        self
    }

    /// Decide whether a signer error means the user refused. A refusal stops all
    /// prompts until `authorize()` is called; any other failure pauses them for
    /// 30 seconds. The default looks for words such as "rejected" or "denied".
    pub fn with_decline_detection(
        mut self,
        is_decline: impl Fn(&SignerError) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.is_decline = Some(Arc::new(is_decline));
        self
    }
}

fn default_is_decline(error: &SignerError) -> bool {
    let message = error.to_string().to_lowercase();
    // A network error, not the user.
    let message = message.replace("connection refused", "");
    [
        "reject",
        "denied",
        "deny",
        "declin",
        "cancel",
        "refus",
        "not allowed",
    ]
    .iter()
    .any(|word| message.contains(word))
}

fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn default_description(context: &AuthorizationDescriptionContext<'_>) -> String {
    // The name comes from the server, so always show the key it is bound to.
    let npub = context
        .server_pubkey
        .to_bech32()
        .unwrap_or_else(|never| match never {});
    let key = format!("{}…{}", &npub[..12], &npub[npub.len() - 6..]);
    let server = match context.server_name {
        Some(name) => {
            let name: String = name
                .chars()
                // Bidi controls could visually reorder the key that follows.
                .filter(|c| !c.is_control() && !is_bidi_control(*c) && *c != '"')
                .take(64)
                .collect();
            format!("\"{name}\" ({key})")
        }
        None => format!("server {key}"),
    };
    format!(
        "Allow this app to use {server} as you until {}",
        context.expires_at.to_human_datetime()
    )
}

/// What the server has said about CEP-75 in its discovery tags.
#[derive(Debug, Default)]
pub(crate) struct ServerAuthorizationInfo {
    pub(crate) support: Option<AuthorizationMode>,
    pub(crate) max_lifetime_secs: Option<u64>,
    name: Option<String>,
    /// Whether any discovery tag has arrived.
    seen: bool,
}

impl ServerAuthorizationInfo {
    /// Learns from an event already verified to be from the server.
    pub(crate) fn learn(&mut self, tags: &Tags) {
        if let Some(mode) = parse_authorization_support(tags) {
            self.support = Some(mode);
        }
        if let Some(secs) = parse_authorization_max_lifetime(tags) {
            self.max_lifetime_secs = Some(secs);
        }
        if let Some(name) = get_tag_value(tags, "name") {
            self.name = Some(name);
        }
        self.seen |= tags.iter().any(|tag| {
            !matches!(
                tag.as_slice().first().map(String::as_str),
                Some("p" | "e") | None
            )
        });
    }
}

/// How a signer round ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Authorized,
    Declined,
    Paused,
    SignerFailed,
    Rejected,
    Plaintext,
    Closed,
}

impl Outcome {
    fn into_result(self) -> Result<()> {
        let message = match self {
            Self::Authorized => return Ok(()),
            Self::Declined => "the user declined the authorization",
            Self::Paused => "authorization is paused after a failure",
            Self::SignerFailed => "the identity signer did not produce a usable authorization",
            Self::Rejected => "the server did not accept the authorization",
            Self::Plaintext => {
                return Err(Error::Validation(
                    "not sending an authorization unencrypted; see allow_plaintext".to_string(),
                ))
            }
            Self::Closed => return Err(Error::Transport("client transport is closed".to_string())),
        };
        Err(Error::Unauthorized(message.to_string()))
    }
}

/// The server's answer to an internal `ping`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PingAnswer {
    Ok,
    AuthorizationRequired,
    Failed,
}

/// What a pending request event is to this module.
enum Tracked {
    /// An internal `ping`; its response never reaches the consumer.
    Ping(oneshot::Sender<PingAnswer>),
    /// A consumer request that may have to be retried.
    Request {
        request: JsonRpcRequest,
        /// The binding generation when it was sent.
        generation: u64,
        retried: bool,
    },
}

#[derive(Debug, Clone, Copy)]
struct Binding {
    created_at: u64,
    expires_at: u64,
}

struct State {
    identity: Option<PublicKey>,
    binding: Option<Binding>,
    had_binding: bool,
    /// Bumped each time the server accepts an authorization.
    generation: u64,
    declined: bool,
    paused_until: Option<Instant>,
    round: Option<watch::Receiver<Option<Outcome>>>,
    /// Keyed by request event id.
    tracked: LruCache<String, Tracked>,
    /// Retry JSON-RPC id (serialized) to the caller's id.
    original_ids: LruCache<String, Value>,
    /// Caller's id (serialized) to the retry id.
    retry_ids: LruCache<String, Value>,
    /// Caller ids (serialized) the consumer has cancelled.
    cancelled: LruCache<String, ()>,
}

fn lru<V>() -> LruCache<String, V> {
    LruCache::new(NonZeroUsize::new(DEFAULT_LRU_SIZE).unwrap_or(NonZeroUsize::MIN))
}

fn now_secs() -> u64 {
    Timestamp::now().as_secs()
}

/// The client's CEP-75 state.
pub(crate) struct ClientAuthorization {
    config: ClientAuthorizationConfig,
    state: Mutex<State>,
    started: AtomicBool,
    next_id: AtomicU64,
}

impl ClientAuthorization {
    pub(crate) fn new(config: ClientAuthorizationConfig) -> Self {
        let state = State {
            identity: config.identity_pubkey,
            binding: None,
            had_binding: false,
            generation: 0,
            declined: false,
            paused_until: None,
            round: None,
            tracked: lru(),
            original_ids: lru(),
            retry_ids: lru(),
            cancelled: lru(),
        };
        Self {
            config,
            state: Mutex::new(state),
            started: AtomicBool::new(false),
            next_id: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn mark_started(&self) {
        self.started.store(true, Ordering::SeqCst);
    }

    /// Drops everything waiting on a response; called on close.
    pub(crate) fn clear(&self) {
        let mut state = self.lock();
        state.tracked.clear();
        state.binding = None;
    }

    /// Forgets the retry bookkeeping of requests that are no longer pending.
    pub(crate) async fn forget_swept(
        &self,
        pending: &super::correlation_store::ClientCorrelationStore,
    ) {
        let ids: Vec<String> = self
            .lock()
            .tracked
            .iter()
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if !pending.contains(&id).await {
                let mut state = self.lock();
                if matches!(state.tracked.peek(&id), Some(Tracked::Request { .. })) {
                    state.tracked.pop(&id);
                }
            }
        }
    }

    fn has_binding(&self) -> bool {
        self.lock()
            .binding
            .is_some_and(|b| b.expires_at > now_secs())
    }

    /// Whether the binding has passed 80% of its lifetime.
    fn should_renew(&self) -> bool {
        self.lock().binding.is_some_and(|b| {
            let now = now_secs();
            now < b.expires_at
                && now >= b.created_at + (b.expires_at - b.created_at).saturating_mul(4) / 5
        })
    }

    fn pause(&self) {
        self.lock().paused_until = Some(Instant::now() + FAILURE_PAUSE);
    }

    /// Called while registering a request. Returns the id the response should
    /// carry, which differs from `request.id` for a retry.
    pub(crate) fn track(&self, event_id: &str, request: &JsonRpcRequest) -> Value {
        let mut state = self.lock();
        let original = state.original_ids.get(&request.id.to_string()).cloned();
        // An internal ping is tracked before it reaches this point.
        if !state.tracked.contains(event_id) {
            if original.is_none() {
                // A reused id is a new request, not the cancelled one.
                state.cancelled.pop(&request.id.to_string());
            }
            let generation = state.generation;
            state.tracked.put(
                event_id.to_string(),
                Tracked::Request {
                    request: request.clone(),
                    generation,
                    retried: original.is_some(),
                },
            );
        }
        original.unwrap_or_else(|| request.id.clone())
    }

    /// Notes a cancellation by the consumer, and points it at the retry if the
    /// cancelled request was resent under another id.
    pub(crate) fn outbound<'a>(&self, message: &'a JsonRpcMessage) -> Cow<'a, JsonRpcMessage> {
        let JsonRpcMessage::Notification(notification) = message else {
            return Cow::Borrowed(message);
        };
        let Some(id) = notification
            .params
            .as_ref()
            .filter(|_| notification.method == CANCELLED_METHOD)
            .and_then(|params| params.get("requestId"))
        else {
            return Cow::Borrowed(message);
        };
        let mut state = self.lock();
        state.cancelled.put(id.to_string(), ());
        let Some(retry_id) = state.retry_ids.get(&id.to_string()).cloned() else {
            return Cow::Borrowed(message);
        };
        let mut rewritten = notification.clone();
        if let Some(params) = rewritten.params.as_mut() {
            params["requestId"] = retry_id;
        }
        Cow::Owned(JsonRpcMessage::Notification(rewritten))
    }
}

/// Clears the shared round even if the task running it panics.
struct RoundGuard(Arc<ClientAuthorization>);

impl Drop for RoundGuard {
    fn drop(&mut self) {
        self.0.lock().round = None;
    }
}

impl ClientSendParts {
    /// Starts a signer round, or joins the one in flight.
    fn start_round(
        &self,
        authorization: &Arc<ClientAuthorization>,
        max_lifetime: Option<u64>,
    ) -> std::result::Result<watch::Receiver<Option<Outcome>>, Outcome> {
        if self.cancel.is_cancelled() {
            return Err(Outcome::Closed);
        }
        let mut state = authorization.lock();
        if let Some(round) = &state.round {
            return Ok(round.clone());
        }
        if state.declined {
            return Err(Outcome::Declined);
        }
        if state
            .paused_until
            .is_some_and(|until| Instant::now() < until)
        {
            return Err(Outcome::Paused);
        }
        let (tx, rx) = watch::channel(None);
        state.round = Some(rx.clone());
        drop(state);

        let parts = self.detached();
        let authorization = Arc::clone(authorization);
        tokio::spawn(async move {
            let guard = RoundGuard(Arc::clone(&authorization));
            let outcome = tokio::select! {
                _ = parts.cancel.cancelled() => Outcome::Closed,
                outcome = parts.run_round(&authorization, max_lifetime) => outcome,
            };
            drop(guard);
            let _ = tx.send(Some(outcome));
        });
        Ok(rx)
    }

    async fn ensure_authorized(
        &self,
        authorization: &Arc<ClientAuthorization>,
        max_lifetime: Option<u64>,
    ) -> Outcome {
        match self.start_round(authorization, max_lifetime) {
            Ok(mut round) => match round.wait_for(Option::is_some).await {
                Ok(outcome) => outcome.unwrap_or(Outcome::Closed),
                Err(_) => Outcome::Closed,
            },
            Err(outcome) => outcome,
        }
    }

    /// A copy that does not keep the consumer channel open.
    pub(crate) fn detached(&self) -> Self {
        Self {
            message_tx: None,
            ..self.clone()
        }
    }

    fn may_present(&self, authorization: &ClientAuthorization) -> bool {
        authorization.config.allow_plaintext
            || self.base().should_encrypt(CTXVM_MESSAGES_KIND, None)
    }

    async fn run_round(
        &self,
        authorization: &ClientAuthorization,
        max_lifetime: Option<u64>,
    ) -> Outcome {
        let config = &authorization.config;
        if !self.may_present(authorization) {
            tracing::warn!(
                target: LOG_TARGET,
                "Not authorizing: encryption is disabled and allow_plaintext is not set"
            );
            return Outcome::Plaintext;
        }

        let known = authorization.lock().identity;
        let identity = match known {
            Some(identity) => identity,
            None => {
                match tokio::time::timeout(SIGNER_TIMEOUT, config.signer.get_public_key()).await {
                    Ok(Ok(identity)) => {
                        authorization.lock().identity = Some(identity);
                        identity
                    }
                    Ok(Err(error)) => return signer_error(authorization, &error),
                    Err(_) => {
                        authorization.pause();
                        return Outcome::SignerFailed;
                    }
                }
            }
        };
        let transport = match self.base().get_public_key().await {
            Ok(transport) => transport,
            Err(error) => {
                tracing::warn!(target: LOG_TARGET, error = %error, "No transport public key");
                return Outcome::SignerFailed;
            }
        };

        let (advertised, name) = {
            let server = self.server_authorization();
            (server.max_lifetime_secs, server.name.clone())
        };
        let lifetime = config
            .lifetime_secs
            .min(
                max_lifetime
                    .or(advertised)
                    .unwrap_or(DEFAULT_AUTHORIZATION_MAX_LIFETIME_SECS),
            )
            .max(1);
        let created_at = Timestamp::now();
        let expires_at = created_at.as_secs().saturating_add(lifetime);
        let context = AuthorizationDescriptionContext {
            server_pubkey: self.server_pubkey,
            server_name: name.as_deref(),
            expires_at: Timestamp::from(expires_at),
        };
        let content = match &config.describe {
            Some(describe) => describe(&context),
            None => default_description(&context),
        };
        let requested = build_authorization_event(
            identity,
            &self.server_pubkey,
            &transport,
            created_at,
            lifetime,
            content,
        );

        let asked = Instant::now();
        let signing = config.signer.sign_event(requested.clone());
        let signed = match tokio::time::timeout(SIGNER_TIMEOUT, signing).await {
            Ok(Ok(signed)) => signed,
            Ok(Err(error)) => return signer_error(authorization, &error),
            Err(_) => {
                authorization.pause();
                return Outcome::SignerFailed;
            }
        };
        if !matches_authorization_request(&signed, &requested) {
            tracing::warn!(
                target: LOG_TARGET,
                "Discarded an authorization event that does not match the request"
            );
            authorization.pause();
            return Outcome::SignerFailed;
        }
        if asked.elapsed() >= SIGNER_TIMEOUT {
            tracing::warn!(target: LOG_TARGET, "Approval took too long to present");
            authorization.pause();
            return Outcome::SignerFailed;
        }

        match self
            .ping(authorization, Some(authorization_tag(&signed)))
            .await
        {
            PingAnswer::Ok => {
                let mut state = authorization.lock();
                state.binding = Some(Binding {
                    created_at: created_at.as_secs(),
                    expires_at,
                });
                state.had_binding = true;
                state.generation += 1;
                state.paused_until = None;
                Outcome::Authorized
            }
            _ => {
                authorization.pause();
                Outcome::Rejected
            }
        }
    }

    /// Sends an internal `ping`, carrying `tag` if given, and waits for the
    /// answer.
    async fn ping(&self, authorization: &ClientAuthorization, tag: Option<Tag>) -> PingAnswer {
        let id = authorization.next_id.fetch_add(1, Ordering::Relaxed);
        let ping = JsonRpcMessage::Request(JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Value::String(format!("cep75-ping-{id}")),
            method: "ping".to_string(),
            params: None,
        });
        let mut tags = BaseTransport::create_recipient_tags(&self.server_pubkey);
        tags.extend(tag);
        let prepared = self
            .base()
            .prepare_mcp_message(
                &ping,
                &self.server_pubkey,
                CTXVM_MESSAGES_KIND,
                tags,
                None,
                Some(self.choose_outbound_gift_wrap_kind()),
            )
            .await;
        let (event_id, event) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                tracing::warn!(target: LOG_TARGET, error = %error, "Failed to prepare ping");
                return PingAnswer::Failed;
            }
        };
        let event_id_hex = event_id.to_hex();
        let (tx, rx) = oneshot::channel();
        authorization
            .lock()
            .tracked
            .put(event_id_hex.clone(), Tracked::Ping(tx));
        let answer = match self
            .publish_single_event(&ping, event_id, event, false, None)
            .await
        {
            Ok(()) => match tokio::time::timeout(self.config.timeout, rx).await {
                Ok(Ok(answer)) => answer,
                _ => PingAnswer::Failed,
            },
            Err(_) => PingAnswer::Failed,
        };
        authorization.lock().tracked.pop(&event_id_hex);
        self.pending_requests.remove(&event_id_hex).await;
        answer
    }

    /// Send-time work for a consumer request: proactive authorization, or
    /// renewal in the background once the binding is old.
    pub(crate) async fn authorize_before_request(&self) {
        let Some(authorization) = &self.authorization else {
            return;
        };
        if authorization.config.proactive && !authorization.has_binding() {
            self.ensure_authorized(authorization, None).await;
        } else if authorization.should_renew() {
            let _ = self.start_round(authorization, None);
        }
    }

    /// Fragments cannot carry the tag and the server drops them without a
    /// binding, so one is established with an ordinary request first.
    pub(crate) async fn authorize_before_fragments(&self) {
        let Some(authorization) = &self.authorization else {
            return;
        };
        if authorization.has_binding() {
            return;
        }
        let (mut wanted, seen) = {
            let server = self.server_authorization();
            (server.support.is_some(), server.seen)
        };
        wanted |= authorization.config.proactive || authorization.lock().had_binding;
        if !wanted && !seen {
            // Nothing heard from the server yet: ask it.
            wanted = self.ping(authorization, None).await == PingAnswer::AuthorizationRequired
                || self.server_authorization().support.is_some();
        }
        if wanted {
            self.ensure_authorized(authorization, None).await;
        }
    }

    pub(crate) fn server_authorization(&self) -> MutexGuard<'_, ServerAuthorizationInfo> {
        self.server_authorization
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// A rejected request creates no server session, so the one-shot tags have
    /// to be sent again.
    fn resend_session_tags(&self) {
        self.has_sent_discovery_tags.store(false, Ordering::Relaxed);
        self.negotiation
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .last_sent = None;
    }

    /// Looks at a response before delivery. Returns `None` when this module has
    /// taken it: an internal `ping`, or a rejection being retried.
    pub(crate) fn intercept_response(
        &self,
        e_tag: &str,
        entry: Option<&PendingRequest>,
        mut message: JsonRpcMessage,
        tx: &mpsc::UnboundedSender<JsonRpcMessage>,
        client_payments: &Option<Arc<ClientPaymentsEngine>>,
    ) -> Option<JsonRpcMessage> {
        let Some(authorization) = &self.authorization else {
            return Some(message);
        };
        let tracked = authorization.lock().tracked.pop(e_tag);
        let required = match &message {
            JsonRpcMessage::ErrorResponse(response) => {
                parse_authorization_required(&response.error)
            }
            _ => None,
        };
        let (request, generation, retried) = match tracked {
            None => return Some(message),
            Some(Tracked::Ping(answer)) => {
                // Any answer but -32044 means the server took the key as bound:
                // a server need not implement `ping`.
                let _ = answer.send(match required {
                    Some(_) => PingAnswer::AuthorizationRequired,
                    None => PingAnswer::Ok,
                });
                return None;
            }
            Some(Tracked::Request {
                request,
                generation,
                retried,
            }) => (request, generation, retried),
        };
        let Some(entry) = entry else {
            return Some(message);
        };

        set_response_id(&mut message, &entry.original_id);
        if retried {
            let mut state = authorization.lock();
            state.original_ids.pop(&request.id.to_string());
            state.retry_ids.pop(&entry.original_id.to_string());
        }
        let Some(required) = required else {
            return Some(message);
        };
        self.resend_session_tags();
        if retried {
            // Never prompt again for this request, nor straight away for others.
            authorization.lock().binding = None;
            authorization.pause();
            return Some(message);
        }

        let parts = self.detached();
        let authorization = Arc::clone(authorization);
        let client_payments = client_payments.clone();
        let tx = tx.clone();
        let entry = entry.clone();
        let e_tag = e_tag.to_string();
        tokio::spawn(async move {
            let cancel = parts.cancel.clone();
            let retry = parts.retry(&authorization, request, generation, &entry, required);
            tokio::select! {
                _ = cancel.cancelled() => {}
                resent = retry => {
                    if resent {
                        return;
                    }
                    let deliverable = match &client_payments {
                        Some(engine) => {
                            engine.on_terminal_response(Some(entry), Some(&e_tag), message)
                        }
                        None => Some(message),
                    };
                    if let Some(message) = deliverable {
                        let _ = tx.send(message);
                    }
                }
            }
        });
        None
    }

    /// Authorizes and resends a rejected request. Returns `false` when the
    /// consumer should get the rejection instead.
    async fn retry(
        &self,
        authorization: &Arc<ClientAuthorization>,
        mut request: JsonRpcRequest,
        generation: u64,
        entry: &PendingRequest,
        required: crate::core::authorization::AuthorizationRequiredErrorData,
    ) -> bool {
        // Sent before the current binding existed: it only needs resending.
        let predates_binding =
            authorization.has_binding() && generation < authorization.lock().generation;
        if !predates_binding {
            authorization.lock().binding = None;
            if self
                .ensure_authorized(authorization, required.max_lifetime)
                .await
                != Outcome::Authorized
            {
                return false;
            }
        }

        let original = entry.original_id.to_string();
        let id = authorization.next_id.fetch_add(1, Ordering::Relaxed);
        // A new JSON-RPC id gives the retry a new event id; a byte-identical
        // event in the same second would be dropped as a replay.
        let retry_id = Value::String(format!("cep75-retry-{id}"));
        {
            let mut state = authorization.lock();
            // Nothing to deliver for a request the consumer gave up on.
            if state.cancelled.pop(&original).is_some() {
                return true;
            }
            state
                .original_ids
                .put(retry_id.to_string(), entry.original_id.clone());
            state.retry_ids.put(original, retry_id.clone());
        }
        request.id = retry_id;
        if let Err(error) = self.send_wire(&JsonRpcMessage::Request(request)).await {
            tracing::warn!(
                target: LOG_TARGET,
                error = %error,
                "Failed to retry a request after authorization"
            );
            return false;
        }
        true
    }
}

fn signer_error(authorization: &ClientAuthorization, error: &SignerError) -> Outcome {
    let declined = match &authorization.config.is_decline {
        Some(is_decline) => is_decline(error),
        None => default_is_decline(error),
    };
    tracing::info!(
        target: LOG_TARGET,
        error = %error,
        declined,
        "The identity signer did not sign the authorization"
    );
    if declined {
        authorization.lock().declined = true;
        Outcome::Declined
    } else {
        authorization.pause();
        Outcome::SignerFailed
    }
}

fn set_response_id(message: &mut JsonRpcMessage, id: &Value) {
    match message {
        JsonRpcMessage::Response(response) => response.id = id.clone(),
        JsonRpcMessage::ErrorResponse(response) => response.id = id.clone(),
        JsonRpcMessage::Request(_) | JsonRpcMessage::Notification(_) => {}
    }
}

/// Controls CEP-75 authorization of a client transport, also after the
/// transport has been moved into an rmcp service.
#[derive(Clone)]
pub struct ClientAuthorizationHandle {
    pub(crate) parts: ClientSendParts,
}

impl fmt::Debug for ClientAuthorizationHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientAuthorizationHandle")
            .finish_non_exhaustive()
    }
}

impl ClientAuthorizationHandle {
    /// Ask the identity signer to authorize this transport key now, also after
    /// an earlier refusal or failure. Call it only on a user's action.
    ///
    /// Returns once the server has accepted the authorization. The transport
    /// must have been started.
    pub async fn authorize(&self) -> Result<()> {
        let Some(authorization) = &self.parts.authorization else {
            return Err(Error::Other("authorization is not configured".to_string()));
        };
        if !authorization.started.load(Ordering::SeqCst) {
            return Err(Error::Transport(
                "client transport is not started".to_string(),
            ));
        }
        {
            let mut state = authorization.lock();
            state.declined = false;
            state.paused_until = None;
        }
        self.parts
            .ensure_authorized(authorization, None)
            .await
            .into_result()
    }

    /// Whether the server has accepted an authorization that has not expired.
    /// The server may still have dropped it.
    pub fn has_authorization(&self) -> bool {
        self.parts
            .authorization
            .as_ref()
            .is_some_and(|authorization| authorization.has_binding())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backend(message: &str) -> SignerError {
        SignerError::from(message)
    }

    #[test]
    fn decline_detection() {
        assert!(default_is_decline(&backend("User rejected the request")));
        assert!(default_is_decline(&backend("permission denied")));
        assert!(!default_is_decline(&backend("relay timed out")));
        assert!(!default_is_decline(&backend("Connection refused")));
    }

    #[test]
    fn description_names_the_key_and_sanitizes_the_server_name() {
        let server_pubkey = Keys::generate().public_key();
        let text = default_description(&AuthorizationDescriptionContext {
            server_pubkey,
            server_name: Some("Weather\"\n\u{202e}(npub1fake)"),
            expires_at: Timestamp::from(1_765_386_400),
        });
        assert!(text.contains("\"Weather(npub1fake)\" (npub1"), "{text}");
        assert!(text.contains("2025-12-10"), "{text}");
    }

    #[test]
    fn cancellation_follows_the_retry_id() {
        let authorization =
            ClientAuthorization::new(ClientAuthorizationConfig::new(Keys::generate()));
        authorization
            .lock()
            .retry_ids
            .put("7".to_string(), Value::from("cep75-retry-0"));
        let cancel = JsonRpcMessage::Notification(crate::core::types::JsonRpcNotification {
            jsonrpc: "2.0".to_string(),
            method: CANCELLED_METHOD.to_string(),
            params: Some(serde_json::json!({ "requestId": 7 })),
        });
        let rewritten = serde_json::to_value(authorization.outbound(&cancel).as_ref()).unwrap();
        assert_eq!(rewritten["params"]["requestId"], "cep75-retry-0");
    }
}
