//! ContextVM protocol constants
//!
//! Event kinds and tag names matching the ContextVM specification.
//! See: <https://contextvm.org>

/// ContextVM messages (ephemeral events, kind 25910)
pub const CTXVM_MESSAGES_KIND: u16 = 25910;

/// Encrypted messages using NIP-59 Gift Wrap (kind 1059)
pub const GIFT_WRAP_KIND: u16 = 1059;

/// Ephemeral variant of NIP-59 Gift Wrap (kind 21059, CEP-19)
///
/// Same structure and semantics as kind 1059, but in NIP-01's ephemeral range.
/// Relays are not expected to store ephemeral events beyond transient forwarding.
pub const EPHEMERAL_GIFT_WRAP_KIND: u16 = 21059;

/// Replaceable relay list metadata event following NIP-65 (CEP-17)
pub const RELAY_LIST_METADATA_KIND: u16 = 10002;

/// CEP-75 transport key authorization event (a Nostr Web Token, kind 27519)
pub const TRANSPORT_AUTHORIZATION_KIND: u16 = 27519;

/// Server announcement (addressable, kind 11316)
pub const SERVER_ANNOUNCEMENT_KIND: u16 = 11316;

/// Tools list (addressable, kind 11317)
pub const TOOLS_LIST_KIND: u16 = 11317;

/// Resources list (addressable, kind 11318)
pub const RESOURCES_LIST_KIND: u16 = 11318;

/// Resource templates list (addressable, kind 11319)
pub const RESOURCETEMPLATES_LIST_KIND: u16 = 11319;

/// Prompts list (addressable, kind 11320)
pub const PROMPTS_LIST_KIND: u16 = 11320;

/// Nostr tag constants
pub mod tags {
    /// Public key tag
    pub const PUBKEY: &str = "p";

    /// Relay URL tag (CEP-17)
    pub const RELAY: &str = "r";

    /// Event ID tag for correlation
    pub const EVENT_ID: &str = "e";

    /// Capability tag for pricing metadata
    pub const CAPABILITY: &str = "cap";

    /// Name tag for server announcements
    pub const NAME: &str = "name";

    /// Website tag for server announcements
    pub const WEBSITE: &str = "website";

    /// Picture tag for server announcements
    pub const PICTURE: &str = "picture";

    /// About tag for server announcements
    pub const ABOUT: &str = "about";

    /// Support encryption tag
    pub const SUPPORT_ENCRYPTION: &str = "support_encryption";

    /// Support ephemeral gift wrap kind (21059) for encrypted messages (CEP-19)
    pub const SUPPORT_ENCRYPTION_EPHEMERAL: &str = "support_encryption_ephemeral";

    /// Support CEP-22 oversized payload transfer via notifications/progress framing
    pub const SUPPORT_OVERSIZED_TRANSFER: &str = "support_oversized_transfer";

    /// Support CEP-41 open-ended streaming via notifications/progress framing
    pub const SUPPORT_OPEN_STREAM: &str = "support_open_stream";

    /// CEP-8 payment method identifier advertisement/negotiation tag.
    pub const PMI: &str = "pmi";

    /// CEP-8 session payment-interaction negotiation tag.
    pub const PAYMENT_INTERACTION: &str = "payment_interaction";

    /// CEP-8 optional bearer-asset direct-payment tag (type/name only; never produced by this SDK).
    pub const DIRECT_PAYMENT: &str = "direct_payment";

    /// CEP-8 optional bearer-asset change tag (type/name only; never produced by this SDK).
    pub const CHANGE: &str = "change";

    /// CEP-75 tag carrying a serialized transport key authorization event.
    pub const AUTHORIZATION: &str = "authorization";

    /// CEP-75 discovery tag: `required` or `optional`.
    pub const SUPPORT_AUTHORIZATION: &str = "support_authorization";

    /// CEP-75 discovery tag: the longest authorization lifetime the server accepts, in seconds.
    pub const AUTHORIZATION_MAX_LIFETIME: &str = "authorization_max_lifetime";
}

/// Maximum message size (1MB)
pub const MAX_MESSAGE_SIZE: usize = 1024 * 1024;

/// Default LRU cache size for deduplication
pub const DEFAULT_LRU_SIZE: usize = 5000;

/// Default timeout for network/relay operations (30 seconds)
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// Default relay targets for discoverability publication (CEP-17).
///
/// These are used as additional publication targets for server metadata,
/// even when they are not part of the server's operational relay list.
pub const DEFAULT_BOOTSTRAP_RELAY_URLS: &[&str] = &[
    "wss://relay.damus.io",
    "wss://relay.primal.net",
    "wss://nos.lol",
    "wss://relay.snort.social/",
    "wss://nostr.mom/",
    "wss://nostr.oxtr.dev/",
];

/// MCP protocol method for the initialization request
pub const INITIALIZE_METHOD: &str = "initialize";

/// MCP protocol method for the initialized notification
pub const NOTIFICATIONS_INITIALIZED_METHOD: &str = "notifications/initialized";

/// Sentinel request ID for the announcement auto-publish flow.
///
/// The synthetic initialize request uses this ID, and each capability-list
/// request uses it as a prefix (`announcement:tools/list`, ...), so the
/// worker routes their responses to the announcement handler rather than the
/// normal client response path. It is also the synthetic caller "pubkey" of
/// every announcement request.
pub const ANNOUNCEMENT_REQUEST_ID: &str = "announcement";

/// Request ID for one announcement capability-list request, e.g.
/// `announcement:tools/list`.
///
/// The list requests are in flight together, and rmcp drops a response whose
/// ID is no longer in flight, so they cannot share one ID: only the first
/// list to answer would be published.
pub(crate) fn announcement_request_id(method: &str) -> String {
    format!("{ANNOUNCEMENT_REQUEST_ID}:{method}")
}

/// Whether a response ID belongs to the announcement auto-publish flow.
///
/// Real requests carry a hex Nostr event ID here, which can never match.
pub(crate) fn is_announcement_request_id(id: &str) -> bool {
    id.strip_prefix(ANNOUNCEMENT_REQUEST_ID)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
}

/// Kinds that should never be encrypted (public announcements)
pub const UNENCRYPTED_KINDS: &[u16] = &[
    SERVER_ANNOUNCEMENT_KIND,
    TOOLS_LIST_KIND,
    RESOURCES_LIST_KIND,
    RESOURCETEMPLATES_LIST_KIND,
    PROMPTS_LIST_KIND,
];

/// The MCP protocol version ContextVM speaks: the newest revision that still
/// has an `initialize` handshake.
///
/// ContextVM sessions (including CEP-35 stateless mode, which emulates
/// `initialize`) are built on the handshake. MCP `2026-07-28` removed it in
/// favour of per-request metadata, so this is deliberately not rmcp's
/// `ProtocolVersion::LATEST`, and it is the same with or without the `rmcp`
/// feature.
pub const fn mcp_protocol_version() -> &'static str {
    "2025-11-25"
}

#[cfg(all(test, feature = "rmcp"))]
mod protocol_version_tests {
    #[test]
    fn matches_rmcp_newest_initialize_version() {
        assert_eq!(
            super::mcp_protocol_version(),
            rmcp::model::ProtocolVersion::LATEST_WITH_INITIALIZE.as_str()
        );
    }
}

// Compile-time range checks (NIP-01 kind ranges).
// Placed at module level so violations are caught in every build, not just `cargo test`.
const _: () = {
    // Ephemeral events: 20000 <= kind < 30000
    assert!(EPHEMERAL_GIFT_WRAP_KIND >= 20000);
    assert!(EPHEMERAL_GIFT_WRAP_KIND < 30000);
    assert!(CTXVM_MESSAGES_KIND >= 20000);
    assert!(CTXVM_MESSAGES_KIND < 30000);
    assert!(TRANSPORT_AUTHORIZATION_KIND >= 20000);
    assert!(TRANSPORT_AUTHORIZATION_KIND < 30000);
    // Replaceable events: 10000 <= kind < 20000
    assert!(RELAY_LIST_METADATA_KIND >= 10000);
    assert!(RELAY_LIST_METADATA_KIND < 20000);
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_event_kind_values_match_spec() {
        assert_eq!(CTXVM_MESSAGES_KIND, 25910);
        assert_eq!(GIFT_WRAP_KIND, 1059);
        assert_eq!(EPHEMERAL_GIFT_WRAP_KIND, 21059);
        assert_eq!(RELAY_LIST_METADATA_KIND, 10002);
        assert_eq!(SERVER_ANNOUNCEMENT_KIND, 11316);
        assert_eq!(TOOLS_LIST_KIND, 11317);
        assert_eq!(RESOURCES_LIST_KIND, 11318);
        assert_eq!(RESOURCETEMPLATES_LIST_KIND, 11319);
        assert_eq!(PROMPTS_LIST_KIND, 11320);
        assert_eq!(TRANSPORT_AUTHORIZATION_KIND, 27519);
    }

    #[test]
    fn test_tag_values_match_ts_sdk() {
        assert_eq!(tags::PUBKEY, "p");
        assert_eq!(tags::RELAY, "r");
        assert_eq!(tags::EVENT_ID, "e");
        assert_eq!(tags::CAPABILITY, "cap");
        assert_eq!(tags::NAME, "name");
        assert_eq!(tags::WEBSITE, "website");
        assert_eq!(tags::PICTURE, "picture");
        assert_eq!(tags::ABOUT, "about");
        assert_eq!(tags::SUPPORT_ENCRYPTION, "support_encryption");
        assert_eq!(
            tags::SUPPORT_ENCRYPTION_EPHEMERAL,
            "support_encryption_ephemeral"
        );
        assert_eq!(
            tags::SUPPORT_OVERSIZED_TRANSFER,
            "support_oversized_transfer"
        );
        assert_eq!(tags::SUPPORT_OPEN_STREAM, "support_open_stream");
        assert_eq!(tags::PMI, "pmi");
        assert_eq!(tags::PAYMENT_INTERACTION, "payment_interaction");
        assert_eq!(tags::DIRECT_PAYMENT, "direct_payment");
        assert_eq!(tags::CHANGE, "change");
        assert_eq!(tags::AUTHORIZATION, "authorization");
        assert_eq!(tags::SUPPORT_AUTHORIZATION, "support_authorization");
        assert_eq!(
            tags::AUTHORIZATION_MAX_LIFETIME,
            "authorization_max_lifetime"
        );
    }

    #[test]
    fn test_announcement_kinds_in_addressable_range() {
        // NIP-01: addressable events are 30000 <= kind < 40000
        // However, the spec uses 11316-11320 which are in the replaceable range.
        // These are parameterized replaceable events per the ContextVM spec.
        for &kind in UNENCRYPTED_KINDS {
            assert!(kind >= 11316);
            assert!(kind <= 11320);
        }
    }

    #[test]
    fn test_bootstrap_relays_are_wss() {
        for url in DEFAULT_BOOTSTRAP_RELAY_URLS {
            assert!(
                url.starts_with("wss://"),
                "Bootstrap relay must use wss: {url}"
            );
        }
    }

    #[test]
    fn test_bootstrap_relays_nonempty() {
        assert!(
            !DEFAULT_BOOTSTRAP_RELAY_URLS.is_empty(),
            "Must have at least one bootstrap relay"
        );
    }

    #[test]
    fn test_mcp_method_constants() {
        assert_eq!(INITIALIZE_METHOD, "initialize");
        assert_eq!(
            NOTIFICATIONS_INITIALIZED_METHOD,
            "notifications/initialized"
        );
    }

    #[test]
    fn test_announcement_request_id() {
        assert_eq!(ANNOUNCEMENT_REQUEST_ID, "announcement");
        // Must differ from the stateless synthetic sentinel used by the worker
        assert_ne!(ANNOUNCEMENT_REQUEST_ID, "contextvm-stateless-init");
    }

    #[test]
    fn test_announcement_request_ids_are_distinct_and_recognised() {
        let methods = [
            "tools/list",
            "resources/list",
            "resources/templates/list",
            "prompts/list",
        ];
        let ids: std::collections::HashSet<String> =
            methods.iter().map(|m| announcement_request_id(m)).collect();
        assert_eq!(ids.len(), methods.len());
        assert!(ids.iter().all(|id| is_announcement_request_id(id)));
        assert!(is_announcement_request_id(ANNOUNCEMENT_REQUEST_ID));

        assert!(!is_announcement_request_id("announcements"));
        assert!(!is_announcement_request_id("contextvm-stateless-init"));
        assert!(!is_announcement_request_id(&"a".repeat(64)));
    }

    #[test]
    fn test_unencrypted_kinds_contains_all_announcements() {
        assert!(UNENCRYPTED_KINDS.contains(&SERVER_ANNOUNCEMENT_KIND));
        assert!(UNENCRYPTED_KINDS.contains(&TOOLS_LIST_KIND));
        assert!(UNENCRYPTED_KINDS.contains(&RESOURCES_LIST_KIND));
        assert!(UNENCRYPTED_KINDS.contains(&RESOURCETEMPLATES_LIST_KIND));
        assert!(UNENCRYPTED_KINDS.contains(&PROMPTS_LIST_KIND));
    }

    #[test]
    fn test_gift_wrap_not_in_unencrypted() {
        assert!(!UNENCRYPTED_KINDS.contains(&GIFT_WRAP_KIND));
        assert!(!UNENCRYPTED_KINDS.contains(&EPHEMERAL_GIFT_WRAP_KIND));
    }
}
