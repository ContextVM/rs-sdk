//! CEP-75 transport key authorization.
//!
//! A user's signer signs a short-lived kind `27519` *authorization event* that
//! lets one transport key act for the user with one server. This module holds
//! the pieces shared by the client and server transports: building and
//! verifying that event, the `authorization` tag that carries it, the
//! `-32044 Authorization Required` error, the discovery tags, and the
//! `params._meta.authPubkey` helpers.
//!
//! The event kind is
//! [`TRANSPORT_AUTHORIZATION_KIND`];
//! the tag names live in [`tags`].

use nostr_sdk::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::core::constants::{tags, TRANSPORT_AUTHORIZATION_KIND};
use crate::core::serializers::get_tag_value;
use crate::core::types::{JsonRpcError, JsonRpcErrorResponse, JsonRpcMessage};

/// JSON-RPC error code: the request needs an authorized transport key.
pub const AUTHORIZATION_REQUIRED_ERROR_CODE: i64 = -32044;

/// JSON-RPC error message paired with [`AUTHORIZATION_REQUIRED_ERROR_CODE`].
pub const AUTHORIZATION_REQUIRED_ERROR_MESSAGE: &str = "Authorization Required";

/// Longest authorization lifetime, in seconds, when a server sets none.
pub const DEFAULT_AUTHORIZATION_MAX_LIFETIME_SECS: u64 = 86_400;

/// How old an authorization event's `created_at` may be at presentation, in seconds.
pub const AUTHORIZATION_FRESHNESS_WINDOW_SECS: u64 = 600;

/// How far in the future an authorization event's `created_at` may be, in seconds.
pub const AUTHORIZATION_CLOCK_SKEW_SECS: u64 = 60;

/// The `_meta` key carrying the authorized identity to the MCP application.
pub const AUTH_PUBKEY_META_KEY: &str = "authPubkey";

const TYP_TAG: &str = "typ";
/// The `typ` claim that sets this CEP's events apart from other kind 27519 tokens.
const TYP_VALUE: &str = "cep-75";
const AUD_TAG: &str = "aud";
const CNF_TAG: &str = "cnf";
const EXP_TAG: &str = "exp";

/// The only tags an authorization event may carry. `scope` is reserved for an
/// extension this SDK does not implement, so it is rejected like any other.
const CLAIM_TAGS: [&str; 4] = [TYP_TAG, AUD_TAG, CNF_TAG, EXP_TAG];

/// Whether a server requires authorization or merely accepts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorizationMode {
    /// Some or all capabilities need an authorized transport key.
    Required,
    /// Authorization is accepted and may change behaviour for authorized users.
    Optional,
}

impl AuthorizationMode {
    /// The `support_authorization` tag value for this mode.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Optional => "optional",
        }
    }

    fn from_tag_value(value: &str) -> Option<Self> {
        match value {
            "required" => Some(Self::Required),
            "optional" => Some(Self::Optional),
            _ => None,
        }
    }
}

/// The `reason` carried by a `-32044` error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorizationRejectionReason {
    /// The transport key has no valid binding, including an expired one.
    Missing,
    /// The presented authorization event failed verification.
    Invalid,
}

impl AuthorizationRejectionReason {
    /// Reads a wire `reason`. Unknown values are treated as [`Self::Missing`].
    pub fn from_wire(value: &str) -> Self {
        match value {
            "invalid" => Self::Invalid,
            _ => Self::Missing,
        }
    }
}

/// `error.data` of a `-32044 Authorization Required` error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AuthorizationRequiredErrorData {
    /// Why the request was rejected.
    pub reason: AuthorizationRejectionReason,
    /// The longest lifetime, in seconds, that the server will accept.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_lifetime: Option<u64>,
}

/// Why a presented authorization was rejected. All of these map to the wire
/// reason [`AuthorizationRejectionReason::Invalid`]; the variants are for logs.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthorizationVerificationError {
    /// The message carries more than one `authorization` tag.
    #[error("more than one authorization tag")]
    MultipleTags,
    /// The `authorization` tag has no value, or it is not a JSON Nostr event.
    #[error("authorization tag does not hold a Nostr event")]
    MalformedTag,
    /// The event is not kind 27519.
    #[error("unexpected event kind {0}")]
    WrongKind(u16),
    /// Not exactly one `typ` tag with value `cep-75`.
    #[error("typ is not cep-75")]
    Type,
    /// The event carries a tag other than `typ`, `aud`, `cnf` and `exp`.
    #[error("unsupported tag {0:?}")]
    UnsupportedTag(String),
    /// Not exactly one `aud` tag naming this server.
    #[error("aud does not name this server")]
    Audience,
    /// Not exactly one `cnf` tag naming the carrying event's signer.
    #[error("cnf does not match the transport key")]
    TransportKey,
    /// Not exactly one `exp` tag holding a Unix timestamp.
    #[error("missing or malformed exp")]
    MalformedExpiry,
    /// `exp` is not later than both `created_at` and the current time.
    #[error("authorization expired")]
    Expired,
    /// `exp - created_at` exceeds the server maximum.
    #[error("lifetime exceeds the server maximum")]
    LifetimeTooLong,
    /// `created_at` is older than the freshness window.
    #[error("authorization is stale")]
    Stale,
    /// `created_at` is later than the current time plus the allowed skew.
    #[error("created_at is in the future")]
    CreatedInFuture,
    /// The event `id` or `sig` does not verify.
    #[error("invalid id or signature")]
    Signature,
}

/// What a server checks a presented authorization event against.
#[derive(Debug, Clone, Copy)]
pub struct AuthorizationVerificationParams {
    /// The verifying server's own pubkey; must equal `aud`.
    pub server_pubkey: PublicKey,
    /// Signer of the kind 25910 event carrying the tag; must equal `cnf`.
    pub transport_pubkey: PublicKey,
    /// The server's current time.
    pub now: Timestamp,
    /// Longest accepted lifetime (`exp - created_at`) in seconds.
    pub max_lifetime_secs: u64,
}

/// A successfully verified authorization, from which a server makes a binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedAuthorization {
    /// The user's identity key (the event's `pubkey`).
    pub identity: PublicKey,
    /// When the authorization expires (`exp`).
    pub expires_at: Timestamp,
    /// When the event was signed.
    pub created_at: Timestamp,
    /// The authorization event `id`, for the server's list of ended bindings.
    pub event_id: EventId,
}

/// Builds the unsigned authorization event for the user's signer.
///
/// `exp` is `created_at + lifetime_secs`, with a lifetime of at least one
/// second. `content` is the description shown to the user. Capping the lifetime
/// at the server's maximum is the caller's job.
pub fn build_authorization_event(
    identity: PublicKey,
    server_pubkey: &PublicKey,
    transport_pubkey: &PublicKey,
    created_at: Timestamp,
    lifetime_secs: u64,
    content: impl Into<String>,
) -> UnsignedEvent {
    let expires_at = created_at.as_secs().saturating_add(lifetime_secs.max(1));
    EventBuilder::new(Kind::Custom(TRANSPORT_AUTHORIZATION_KIND), content)
        .tags([
            custom_tag(TYP_TAG, TYP_VALUE),
            custom_tag(AUD_TAG, server_pubkey.to_hex()),
            custom_tag(CNF_TAG, transport_pubkey.to_hex()),
            custom_tag(EXP_TAG, expires_at.to_string()),
        ])
        .custom_created_at(created_at)
        .build(identity)
}

/// Checks that a signer returned the event the client asked for: signed by the
/// requested identity, with the same `typ`, `aud`, `cnf` and `exp` and no other tags.
/// A client MUST discard the event otherwise.
pub fn matches_authorization_request(signed: &Event, requested: &UnsignedEvent) -> bool {
    signed.kind == requested.kind
        && signed.pubkey == requested.pubkey
        && signed.tags.len() == requested.tags.len()
        && CLAIM_TAGS.iter().all(|name| {
            let wanted = single_tag_value(&requested.tags, name);
            wanted.is_some() && single_tag_value(&signed.tags, name) == wanted
        })
        && signed.verify().is_ok()
}

/// Verifies a presented authorization event against every rule of CEP-75
/// *Server Verification* except the ended-bindings list, which needs server
/// state: check [`VerifiedAuthorization::event_id`] against it.
///
/// This also does not enforce one identity per transport key; compare
/// [`VerifiedAuthorization::identity`] with any binding on record.
pub fn verify_authorization_event(
    event: &Event,
    params: &AuthorizationVerificationParams,
) -> Result<VerifiedAuthorization, AuthorizationVerificationError> {
    use AuthorizationVerificationError as Rejected;

    if event.kind != Kind::Custom(TRANSPORT_AUTHORIZATION_KIND) {
        return Err(Rejected::WrongKind(event.kind.as_u16()));
    }

    // An unknown tag may be a restriction, which must never be silently dropped.
    for tag in event.tags.iter() {
        let name = tag.as_slice().first().map(String::as_str).unwrap_or("");
        if !CLAIM_TAGS.contains(&name) {
            return Err(Rejected::UnsupportedTag(name.to_string()));
        }
    }

    if single_tag_value(&event.tags, TYP_TAG) != Some(TYP_VALUE) {
        return Err(Rejected::Type);
    }
    if single_tag_value(&event.tags, AUD_TAG) != Some(params.server_pubkey.to_hex().as_str()) {
        return Err(Rejected::Audience);
    }
    if single_tag_value(&event.tags, CNF_TAG) != Some(params.transport_pubkey.to_hex().as_str()) {
        return Err(Rejected::TransportKey);
    }
    let exp = single_tag_value(&event.tags, EXP_TAG)
        .and_then(parse_seconds)
        .ok_or(Rejected::MalformedExpiry)?;

    let now = params.now.as_secs();
    let created_at = event.created_at.as_secs();
    if exp <= created_at || exp <= now {
        return Err(Rejected::Expired);
    }
    if exp - created_at > params.max_lifetime_secs {
        return Err(Rejected::LifetimeTooLong);
    }
    if created_at < now.saturating_sub(AUTHORIZATION_FRESHNESS_WINDOW_SECS) {
        return Err(Rejected::Stale);
    }
    if created_at > now.saturating_add(AUTHORIZATION_CLOCK_SKEW_SECS) {
        return Err(Rejected::CreatedInFuture);
    }

    // Last, as the most expensive check.
    event.verify().map_err(|_| Rejected::Signature)?;

    Ok(VerifiedAuthorization {
        identity: event.pubkey,
        expires_at: Timestamp::from(exp),
        created_at: event.created_at,
        event_id: event.id,
    })
}

/// The `authorization` tag carrying a signed authorization event.
pub fn authorization_tag(event: &Event) -> Tag {
    custom_tag(tags::AUTHORIZATION, event.as_json())
}

/// Reads the `authorization` tag of a kind 25910 event.
///
/// Returns `Ok(None)` when there is no tag. The returned event is unverified:
/// pass it to [`verify_authorization_event`]. Servers must only call this for
/// JSON-RPC requests, and ignore the tag on notifications and responses.
pub fn parse_authorization_tag(
    event_tags: &Tags,
) -> Result<Option<Event>, AuthorizationVerificationError> {
    let mut matches = event_tags
        .iter()
        .map(Tag::as_slice)
        .filter(|tag| tag.first().map(String::as_str) == Some(tags::AUTHORIZATION));
    let Some(tag) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Err(AuthorizationVerificationError::MultipleTags);
    }
    tag.get(1)
        .and_then(|json| Event::from_json(json).ok())
        .map(Some)
        .ok_or(AuthorizationVerificationError::MalformedTag)
}

/// Builds a `-32044 Authorization Required` error response to a request.
pub fn authorization_required_response(
    id: Value,
    reason: AuthorizationRejectionReason,
    max_lifetime_secs: Option<u64>,
) -> JsonRpcErrorResponse {
    let data = AuthorizationRequiredErrorData {
        reason,
        max_lifetime: max_lifetime_secs,
    };
    JsonRpcErrorResponse {
        jsonrpc: "2.0".to_string(),
        id,
        error: JsonRpcError {
            code: AUTHORIZATION_REQUIRED_ERROR_CODE,
            message: AUTHORIZATION_REQUIRED_ERROR_MESSAGE.to_string(),
            data: serde_json::to_value(data).ok(),
        },
    }
}

/// Returns the data of a `-32044` error, or `None` for any other error.
///
/// Lenient: a missing or unknown `reason` reads as `missing`, and a
/// `max_lifetime` that is not a positive integer is ignored.
pub fn parse_authorization_required(
    error: &JsonRpcError,
) -> Option<AuthorizationRequiredErrorData> {
    if error.code != AUTHORIZATION_REQUIRED_ERROR_CODE {
        return None;
    }
    let field = |name| error.data.as_ref().and_then(|data| data.get(name));
    Some(AuthorizationRequiredErrorData {
        reason: field("reason")
            .and_then(Value::as_str)
            .map_or(AuthorizationRejectionReason::Missing, |reason| {
                AuthorizationRejectionReason::from_wire(reason)
            }),
        max_lifetime: field("max_lifetime")
            .and_then(Value::as_u64)
            .filter(|secs| *secs > 0),
    })
}

/// The server's discovery tags: `support_authorization`, plus
/// `authorization_max_lifetime` when the server sets one.
pub fn authorization_discovery_tags(
    mode: AuthorizationMode,
    max_lifetime_secs: Option<u64>,
) -> Vec<Tag> {
    let mut out = vec![custom_tag(tags::SUPPORT_AUTHORIZATION, mode.as_str())];
    if let Some(secs) = max_lifetime_secs {
        out.push(custom_tag(
            tags::AUTHORIZATION_MAX_LIFETIME,
            secs.to_string(),
        ));
    }
    out
}

/// Reads `support_authorization`; absent or unrecognised values give `None`.
pub fn parse_authorization_support(event_tags: &Tags) -> Option<AuthorizationMode> {
    get_tag_value(event_tags, tags::SUPPORT_AUTHORIZATION)
        .and_then(|value| AuthorizationMode::from_tag_value(&value))
}

/// Reads `authorization_max_lifetime`. When `None`, clients assume
/// [`DEFAULT_AUTHORIZATION_MAX_LIFETIME_SECS`].
pub fn parse_authorization_max_lifetime(event_tags: &Tags) -> Option<u64> {
    get_tag_value(event_tags, tags::AUTHORIZATION_MAX_LIFETIME)
        .and_then(|value| parse_seconds(&value))
        .filter(|secs| *secs > 0)
}

/// Removes a client-supplied `authPubkey` from `params._meta`.
///
/// Servers MUST apply this to every inbound request and notification, whether
/// or not they inject an identity. A top-level `_meta` needs no handling:
/// [`JsonRpcMessage`] has no such field, so parsing already discards it.
pub fn strip_auth_pubkey(message: &mut JsonRpcMessage) {
    if let Some(meta) = params_mut(message)
        .and_then(|params| params.as_mut())
        .and_then(|params| params.get_mut("_meta"))
        .and_then(Value::as_object_mut)
    {
        meta.remove(AUTH_PUBKEY_META_KEY);
    }
}

/// Sets `params._meta.authPubkey` on a request or notification, creating
/// `params` and `_meta` if needed and replacing any existing value.
///
/// Responses are left alone, as are non-object `params`, which MCP never sends.
pub fn inject_auth_pubkey(message: &mut JsonRpcMessage, identity: &PublicKey) {
    let Some(params) = params_mut(message) else {
        return;
    };
    let Some(params) = params
        .get_or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
    else {
        return;
    };
    let meta = params
        .entry("_meta")
        .or_insert_with(|| Value::Object(Map::new()));
    if !meta.is_object() {
        *meta = Value::Object(Map::new());
    }
    if let Some(meta) = meta.as_object_mut() {
        meta.insert(
            AUTH_PUBKEY_META_KEY.to_string(),
            Value::String(identity.to_hex()),
        );
    }
}

fn params_mut(message: &mut JsonRpcMessage) -> Option<&mut Option<Value>> {
    match message {
        JsonRpcMessage::Request(request) => Some(&mut request.params),
        JsonRpcMessage::Notification(notification) => Some(&mut notification.params),
        JsonRpcMessage::Response(_) | JsonRpcMessage::ErrorResponse(_) => None,
    }
}

fn custom_tag(name: &str, value: impl Into<String>) -> Tag {
    Tag::custom(TagKind::Custom(name.to_string().into()), [value.into()])
}

/// The value of the only tag named `name`; `None` if absent, repeated or empty.
fn single_tag_value<'a>(event_tags: &'a Tags, name: &str) -> Option<&'a str> {
    let mut matches = event_tags
        .iter()
        .map(Tag::as_slice)
        .filter(|tag| tag.first().map(String::as_str) == Some(name));
    match (matches.next(), matches.next()) {
        (Some(tag), None) => tag.get(1).map(String::as_str),
        _ => None,
    }
}

/// Digits only: `u64::from_str` alone would also accept a leading `+`.
fn parse_seconds(value: &str) -> Option<u64> {
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::serializers::nostr_event_to_mcp_message;
    use serde_json::json;

    use AuthorizationVerificationError as Rejected;

    const NOW: u64 = 1_765_300_000;
    const LIFETIME: u64 = 3600;

    struct Fixture {
        identity: Keys,
        server: PublicKey,
        transport: PublicKey,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                identity: Keys::generate(),
                server: Keys::generate().public_key(),
                transport: Keys::generate().public_key(),
            }
        }

        fn params(&self) -> AuthorizationVerificationParams {
            AuthorizationVerificationParams {
                server_pubkey: self.server,
                transport_pubkey: self.transport,
                now: Timestamp::from(NOW),
                max_lifetime_secs: DEFAULT_AUTHORIZATION_MAX_LIFETIME_SECS,
            }
        }

        fn template(&self, created_at: u64, lifetime: u64) -> UnsignedEvent {
            build_authorization_event(
                self.identity.public_key(),
                &self.server,
                &self.transport,
                Timestamp::from(created_at),
                lifetime,
                "Allow this app",
            )
        }

        fn claims(&self) -> Vec<Vec<String>> {
            vec![
                vec!["typ".into(), "cep-75".into()],
                vec!["aud".into(), self.server.to_hex()],
                vec!["cnf".into(), self.transport.to_hex()],
                vec!["exp".into(), (NOW + LIFETIME).to_string()],
            ]
        }

        fn sign_tags(&self, claims: Vec<Vec<String>>) -> Event {
            EventBuilder::new(Kind::Custom(TRANSPORT_AUTHORIZATION_KIND), "")
                .tags(claims.into_iter().map(|t| Tag::parse(t).unwrap()))
                .custom_created_at(Timestamp::from(NOW))
                .sign_with_keys(&self.identity)
                .unwrap()
        }

        fn sign(&self, created_at: u64, lifetime: u64) -> Event {
            self.template(created_at, lifetime)
                .sign_with_keys(&self.identity)
                .unwrap()
        }

        fn verify(&self, event: &Event) -> Result<VerifiedAuthorization, Rejected> {
            verify_authorization_event(event, &self.params())
        }
    }

    #[test]
    fn spec_values() {
        assert_eq!(AUTHORIZATION_REQUIRED_ERROR_CODE, -32044);
        assert_eq!(
            AUTHORIZATION_REQUIRED_ERROR_MESSAGE,
            "Authorization Required"
        );
        assert_eq!(DEFAULT_AUTHORIZATION_MAX_LIFETIME_SECS, 86_400);
        assert_eq!(AUTHORIZATION_FRESHNESS_WINDOW_SECS, 600);
        assert_eq!(AUTHORIZATION_CLOCK_SKEW_SECS, 60);
    }

    #[test]
    fn template_holds_the_claims() {
        let f = Fixture::new();
        let template = f.template(NOW, LIFETIME);
        assert_eq!(template.kind, Kind::Custom(TRANSPORT_AUTHORIZATION_KIND));
        assert_eq!(template.pubkey, f.identity.public_key());
        assert_eq!(template.created_at, Timestamp::from(NOW));
        assert_eq!(template.content, "Allow this app");
        let built: Vec<Vec<String>> = template
            .tags
            .iter()
            .map(|t| t.as_slice().to_vec())
            .collect();
        assert_eq!(built, f.claims());
        assert_eq!(
            single_tag_value(&f.template(NOW, 0).tags, "exp"),
            Some((NOW + 1).to_string().as_str())
        );
    }

    #[test]
    fn accepts_a_valid_event() {
        let f = Fixture::new();
        let event = f.sign(NOW, LIFETIME);
        assert_eq!(
            f.verify(&event),
            Ok(VerifiedAuthorization {
                identity: f.identity.public_key(),
                expires_at: Timestamp::from(NOW + LIFETIME),
                created_at: Timestamp::from(NOW),
                event_id: event.id,
            })
        );
    }

    #[test]
    fn accepts_the_time_boundaries() {
        let f = Fixture::new();
        for (created_at, lifetime) in [
            (NOW - AUTHORIZATION_FRESHNESS_WINDOW_SECS, LIFETIME),
            (NOW + AUTHORIZATION_CLOCK_SKEW_SECS, LIFETIME),
            (NOW, DEFAULT_AUTHORIZATION_MAX_LIFETIME_SECS),
            (NOW, 1),
        ] {
            assert!(f.verify(&f.sign(created_at, lifetime)).is_ok());
        }
    }

    #[test]
    fn rejects_times_outside_the_rules() {
        let f = Fixture::new();
        let cases = [
            (NOW - 100, 100, Rejected::Expired),
            (
                NOW,
                DEFAULT_AUTHORIZATION_MAX_LIFETIME_SECS + 1,
                Rejected::LifetimeTooLong,
            ),
            (
                NOW - AUTHORIZATION_FRESHNESS_WINDOW_SECS - 1,
                LIFETIME,
                Rejected::Stale,
            ),
            (
                NOW + AUTHORIZATION_CLOCK_SKEW_SECS + 1,
                LIFETIME,
                Rejected::CreatedInFuture,
            ),
        ];
        for (created_at, lifetime, expected) in cases {
            assert_eq!(f.verify(&f.sign(created_at, lifetime)), Err(expected));
        }
    }

    #[test]
    fn rejects_exp_not_after_created_at() {
        // Signed within the skew, with `exp` after `now` but not after `created_at`.
        let f = Fixture::new();
        let mut claims = f.claims();
        claims[3][1] = (NOW + 30).to_string();
        let event = EventBuilder::new(Kind::Custom(TRANSPORT_AUTHORIZATION_KIND), "")
            .tags(claims.into_iter().map(|t| Tag::parse(t).unwrap()))
            .custom_created_at(Timestamp::from(NOW + 30))
            .sign_with_keys(&f.identity)
            .unwrap();
        assert_eq!(f.verify(&event), Err(Rejected::Expired));
    }

    #[test]
    fn rejects_the_wrong_kind() {
        let f = Fixture::new();
        let event = EventBuilder::new(Kind::Custom(1), "")
            .tags(f.template(NOW, LIFETIME).tags.clone().to_vec())
            .custom_created_at(Timestamp::from(NOW))
            .sign_with_keys(&f.identity)
            .unwrap();
        assert_eq!(f.verify(&event), Err(Rejected::WrongKind(1)));
    }

    #[test]
    fn rejects_a_tampered_event_or_signature() {
        let f = Fixture::new();
        let mut tampered = f.sign(NOW, LIFETIME);
        tampered.content = "changed".to_string();
        assert_eq!(f.verify(&tampered), Err(Rejected::Signature));

        let mut wrong_sig = f.sign(NOW, LIFETIME);
        wrong_sig.sig = f.sign(NOW, LIFETIME + 1).sig;
        assert_eq!(f.verify(&wrong_sig), Err(Rejected::Signature));
    }

    #[test]
    fn rejects_bad_claims() {
        let f = Fixture::new();
        let other = Keys::generate().public_key().to_hex();
        for (index, expected) in [
            (0, Rejected::Type),
            (1, Rejected::Audience),
            (2, Rejected::TransportKey),
            (3, Rejected::MalformedExpiry),
        ] {
            let mut missing = f.claims();
            missing.remove(index);
            assert_eq!(f.verify(&f.sign_tags(missing)), Err(expected.clone()));

            let mut repeated = f.claims();
            repeated.push(repeated[index].clone());
            assert_eq!(f.verify(&f.sign_tags(repeated)), Err(expected.clone()));

            let mut valueless = f.claims();
            valueless[index].truncate(1);
            assert_eq!(f.verify(&f.sign_tags(valueless)), Err(expected.clone()));

            let mut wrong = f.claims();
            wrong[index][1] = if index == 3 {
                "soon".to_string()
            } else {
                other.clone()
            };
            assert_eq!(f.verify(&f.sign_tags(wrong)), Err(expected));
        }
        for exp in [
            "",
            "+1765303600",
            "-1",
            "1765303600.5",
            "99999999999999999999",
        ] {
            let mut claims = f.claims();
            claims[3][1] = exp.to_string();
            assert_eq!(
                f.verify(&f.sign_tags(claims)),
                Err(Rejected::MalformedExpiry),
                "exp {exp:?}"
            );
        }
    }

    #[test]
    fn rejects_scope_and_unknown_tags() {
        let f = Fixture::new();
        for name in ["scope", "iat", "p"] {
            let mut claims = f.claims();
            claims.push(vec![name.to_string(), "1".to_string()]);
            assert_eq!(
                f.verify(&f.sign_tags(claims)),
                Err(Rejected::UnsupportedTag(name.to_string()))
            );
        }
    }

    #[test]
    fn signed_event_must_match_the_request() {
        let f = Fixture::new();
        let requested = f.template(NOW, LIFETIME);
        let signed = f.sign(NOW, LIFETIME);
        assert!(matches_authorization_request(&signed, &requested));

        assert!(!matches_authorization_request(
            &f.sign(NOW, LIFETIME * 2),
            &requested
        ));

        let mut extra = f.claims();
        extra.push(vec!["scope".into(), "x".into()]);
        assert!(!matches_authorization_request(
            &f.sign_tags(extra),
            &requested
        ));

        let other_signer = EventBuilder::new(requested.kind, "")
            .tags(requested.tags.clone().to_vec())
            .sign_with_keys(&Keys::generate())
            .unwrap();
        assert!(!matches_authorization_request(&other_signer, &requested));

        let mut tampered = signed;
        tampered.content = "changed".to_string();
        assert!(!matches_authorization_request(&tampered, &requested));
    }

    #[test]
    fn tag_round_trips() {
        let f = Fixture::new();
        let event = f.sign(NOW, LIFETIME);
        let event_tags = Tags::from_list(vec![authorization_tag(&event)]);
        assert_eq!(parse_authorization_tag(&event_tags), Ok(Some(event)));
    }

    #[test]
    fn tag_absent_repeated_or_malformed() {
        let f = Fixture::new();
        assert_eq!(parse_authorization_tag(&Tags::new()), Ok(None));

        let tag = authorization_tag(&f.sign(NOW, LIFETIME));
        assert_eq!(
            parse_authorization_tag(&Tags::from_list(vec![tag.clone(), tag])),
            Err(Rejected::MultipleTags)
        );

        for raw in [
            vec!["authorization"],
            vec!["authorization", "{"],
            vec!["authorization", r#"{"kind":27519}"#],
        ] {
            let event_tags = Tags::from_list(vec![Tag::parse(raw).unwrap()]);
            assert_eq!(
                parse_authorization_tag(&event_tags),
                Err(Rejected::MalformedTag)
            );
        }
    }

    #[test]
    fn error_response_wire_shape() {
        let response = authorization_required_response(
            json!(2),
            AuthorizationRejectionReason::Missing,
            Some(86_400),
        );
        assert_eq!(
            serde_json::to_value(&response).unwrap(),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "error": {
                    "code": -32044,
                    "message": "Authorization Required",
                    "data": { "reason": "missing", "max_lifetime": 86400 }
                }
            })
        );
        assert_eq!(
            parse_authorization_required(&response.error),
            Some(AuthorizationRequiredErrorData {
                reason: AuthorizationRejectionReason::Missing,
                max_lifetime: Some(86_400),
            })
        );

        let invalid = authorization_required_response(
            json!("a"),
            AuthorizationRejectionReason::Invalid,
            None,
        );
        assert_eq!(invalid.error.data, Some(json!({ "reason": "invalid" })));
    }

    #[test]
    fn error_parsing_is_lenient() {
        let error = |code, data| JsonRpcError {
            code,
            message: String::new(),
            data,
        };
        let missing = Some(AuthorizationRequiredErrorData {
            reason: AuthorizationRejectionReason::Missing,
            max_lifetime: None,
        });
        for data in [
            None,
            Some(json!("nope")),
            Some(json!({ "reason": "expired_scope", "max_lifetime": 0 })),
            Some(json!({ "max_lifetime": "600" })),
        ] {
            assert_eq!(parse_authorization_required(&error(-32044, data)), missing);
        }
        assert_eq!(parse_authorization_required(&error(-32042, None)), None);
    }

    #[test]
    fn discovery_tags_round_trip() {
        for mode in [AuthorizationMode::Required, AuthorizationMode::Optional] {
            let event_tags = Tags::from_list(authorization_discovery_tags(mode, Some(600)));
            assert_eq!(parse_authorization_support(&event_tags), Some(mode));
            assert_eq!(parse_authorization_max_lifetime(&event_tags), Some(600));
        }
        assert_eq!(
            authorization_discovery_tags(AuthorizationMode::Required, None).len(),
            1
        );
        let junk = Tags::from_list(vec![
            custom_tag(tags::SUPPORT_AUTHORIZATION, "maybe"),
            custom_tag(tags::AUTHORIZATION_MAX_LIFETIME, "0"),
        ]);
        assert_eq!(parse_authorization_support(&junk), None);
        assert_eq!(parse_authorization_max_lifetime(&junk), None);
    }

    fn parse(value: Value) -> JsonRpcMessage {
        nostr_event_to_mcp_message(&value.to_string()).unwrap()
    }

    #[test]
    fn strips_forged_auth_pubkey() {
        for id in [Some(1), None] {
            let mut raw = json!({
                "jsonrpc": "2.0",
                "method": "tools/call",
                "params": { "_meta": { "authPubkey": "forged", "keep": 1 } },
                "_meta": { "authPubkey": "forged" }
            });
            if let Some(id) = id {
                raw["id"] = json!(id);
            }
            let mut message = parse(raw);
            strip_auth_pubkey(&mut message);
            let out = serde_json::to_value(&message).unwrap();
            assert_eq!(out["params"], json!({ "_meta": { "keep": 1 } }));
            assert!(out.get("_meta").is_none());
        }
    }

    #[test]
    fn injects_auth_pubkey() {
        let identity = Keys::generate().public_key();
        let expected = json!(identity.to_hex());
        for params in [
            None,
            Some(json!({})),
            Some(json!({ "_meta": null })),
            Some(json!({ "_meta": { "authPubkey": "forged", "clientPubkey": "t" } })),
        ] {
            let mut raw = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
            if let Some(params) = params {
                raw["params"] = params;
            }
            let mut message = parse(raw);
            inject_auth_pubkey(&mut message, &identity);
            let out = serde_json::to_value(&message).unwrap();
            assert_eq!(out["params"]["_meta"]["authPubkey"], expected);
        }
    }

    #[test]
    fn meta_helpers_leave_other_shapes_alone() {
        let identity = Keys::generate().public_key();
        for raw in [
            json!({ "jsonrpc": "2.0", "method": "x", "params": [1] }),
            json!({ "jsonrpc": "2.0", "id": 1, "result": {} }),
        ] {
            let mut message = parse(raw.clone());
            strip_auth_pubkey(&mut message);
            inject_auth_pubkey(&mut message, &identity);
            assert_eq!(serde_json::to_value(&message).unwrap(), raw);
        }
    }
}
