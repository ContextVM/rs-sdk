//! Discovery tag utilities for CEP-35 capability exchange.
//!
//! Ports the TS SDK's `discovery-tags.ts` module. Provides functions to filter,
//! parse, and learn discovery tags on Nostr events exchanged between MCP clients
//! and servers.

use nostr_sdk::prelude::*;

use crate::core::constants::tags;
use crate::payments::tags::parse_pmi_tag;

/// Tag names that are excluded from discovery tags: routing, and the CEP-75
/// `authorization` credential, which is private to one message.
const NON_DISCOVERY_TAG_NAMES: &[&str] = &["p", "e", tags::AUTHORIZATION];

/// Capability flags learned from inbound peer discovery tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PeerCapabilities {
    /// Peer supports NIP-44/NIP-59 encrypted messaging.
    pub supports_encryption: bool,
    /// Peer supports ephemeral gift wraps (kind 21059, CEP-19).
    pub supports_ephemeral_encryption: bool,
    /// Peer supports CEP-22 oversized payload transfer.
    pub supports_oversized_transfer: bool,
    /// Peer supports CEP-41 open-ended streaming.
    pub supports_open_stream: bool,
}

/// Returns `true` when the tag list contains a single-valued tag whose name matches `name`.
///
/// A single-valued tag is a tag array whose only element is the tag name itself,
/// e.g. `["support_encryption"]`.
pub fn has_single_tag(tags: &[Tag], name: &str) -> bool {
    tags.iter().any(|tag| {
        let v = tag.clone().to_vec();
        v.len() == 1 && v[0] == name
    })
}

/// Filters out routing tags (`p`, `e`) and the CEP-75 `authorization` tag and
/// returns cloned discovery tags.
///
/// Mirrors TS SDK `getDiscoveryTags()`.
pub fn get_discovery_tags(tags: &[Tag]) -> Vec<Tag> {
    tags.iter()
        .filter(|tag| {
            let v = (*tag).clone().to_vec();
            match v.first() {
                Some(name) => !NON_DISCOVERY_TAG_NAMES.contains(&name.as_str()),
                None => false,
            }
        })
        .cloned()
        .collect()
}

/// Inspects tags and returns discovered peer capabilities.
///
/// Mirrors TS SDK `learnPeerCapabilities()`.
pub fn learn_peer_capabilities(tags: &[Tag]) -> PeerCapabilities {
    PeerCapabilities {
        supports_encryption: has_single_tag(tags, tags::SUPPORT_ENCRYPTION),
        supports_ephemeral_encryption: has_single_tag(tags, tags::SUPPORT_ENCRYPTION_EPHEMERAL),
        supports_oversized_transfer: has_single_tag(tags, tags::SUPPORT_OVERSIZED_TRANSFER),
        supports_open_stream: has_single_tag(tags, tags::SUPPORT_OPEN_STREAM),
    }
}

// ── CEP-8 payment negotiation tags ──────────────────────────────────

/// Collects every `pmi` tag value (index 1), in tag order. Empty when none are present.
///
/// CEP-8 sends one 2-element `pmi` tag per payment method, in preference order, so this is a
/// multi-valued collector rather than a boolean flag. Mirrors TS SDK's client-PMI filter/map in
/// `inbound-coordinator.ts`.
pub fn extract_pmis(tags: &[Tag]) -> Vec<String> {
    tags.iter().filter_map(parse_pmi_tag).collect()
}

/// Returns the value (index 1) of the **first** `payment_interaction` tag, raw, or `None` when
/// absent.
///
/// The value is deliberately not parsed into a mode here: negotiation distinguishes "absent"
/// (inherit the current effective mode) from "present but unrecognized" (downgrade to
/// `transparent`), and a parse that mapped both to `None` would collapse the two. Mirrors TS SDK's
/// `tags.find(...)` in `inbound-coordinator.ts`.
pub fn extract_payment_interaction(tags: &[Tag]) -> Option<String> {
    tags.iter().find_map(|tag| {
        let parts = tag.clone().to_vec();
        match (parts.first().map(String::as_str), parts.get(1)) {
            (Some(name), Some(value)) if name == tags::PAYMENT_INTERACTION => Some(value.clone()),
            _ => None,
        }
    })
}

/// Parsed capability flags together with the raw discovery tags.
#[derive(Debug, Clone)]
pub struct DiscoveredPeerCapabilities {
    /// The filtered discovery tags (routing tags stripped).
    pub discovery_tags: Vec<Tag>,
    /// Parsed capability flags.
    pub capabilities: PeerCapabilities,
}

/// Parses peer discovery tags into normalized capability flags plus the raw
/// discovery tags for storage/forwarding.
///
/// Mirrors TS SDK `parseDiscoveredPeerCapabilities()`.
pub fn parse_discovered_peer_capabilities(tags: &[Tag]) -> DiscoveredPeerCapabilities {
    let discovery_tags = get_discovery_tags(tags);
    let capabilities = learn_peer_capabilities(&discovery_tags);
    DiscoveredPeerCapabilities {
        discovery_tags,
        capabilities,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_tag(parts: &[&str]) -> Tag {
        let kind = TagKind::Custom(parts[0].into());
        let values: Vec<String> = parts[1..].iter().map(|s| s.to_string()).collect();
        Tag::custom(kind, values)
    }

    fn tag_name(tag: &Tag) -> String {
        tag.clone().to_vec()[0].clone()
    }

    // ── has_single_tag ──────────────────────────────────────────────

    #[test]
    fn has_single_tag_finds_present() {
        let tags = vec![make_tag(&["support_encryption"])];
        assert!(has_single_tag(&tags, "support_encryption"));
    }

    #[test]
    fn has_single_tag_ignores_multi_value() {
        let tags = vec![make_tag(&["support_encryption", "extra"])];
        assert!(!has_single_tag(&tags, "support_encryption"));
    }

    #[test]
    fn has_single_tag_returns_false_when_absent() {
        let tags = vec![make_tag(&["other_tag"])];
        assert!(!has_single_tag(&tags, "support_encryption"));
    }

    #[test]
    fn has_single_tag_empty_tags() {
        assert!(!has_single_tag(&[], "support_encryption"));
    }

    // ── get_discovery_tags ──────────────────────────────────────────

    #[test]
    fn get_discovery_tags_filters_routing_tags() {
        let tags = vec![
            Tag::public_key(Keys::generate().public_key()),
            Tag::event(EventId::all_zeros()),
            make_tag(&["support_encryption"]),
            make_tag(&["name", "My Server"]),
        ];
        let discovery = get_discovery_tags(&tags);
        assert_eq!(discovery.len(), 2);
        assert_eq!(tag_name(&discovery[0]), "support_encryption");
        assert_eq!(tag_name(&discovery[1]), "name");
    }

    #[test]
    fn get_discovery_tags_excludes_authorization() {
        let tags = vec![make_tag(&["authorization", "{}"]), make_tag(&["name", "S"])];
        let discovery = get_discovery_tags(&tags);
        assert_eq!(discovery.len(), 1);
        assert_eq!(tag_name(&discovery[0]), "name");
    }

    #[test]
    fn get_discovery_tags_empty_input() {
        let discovery = get_discovery_tags(&[]);
        assert!(discovery.is_empty());
    }

    #[test]
    fn get_discovery_tags_all_routing() {
        let tags = vec![
            Tag::public_key(Keys::generate().public_key()),
            Tag::event(EventId::all_zeros()),
        ];
        let discovery = get_discovery_tags(&tags);
        assert!(discovery.is_empty());
    }

    #[test]
    fn get_discovery_tags_preserves_order() {
        let tags = vec![
            make_tag(&["about", "hello"]),
            Tag::public_key(Keys::generate().public_key()),
            make_tag(&["website", "https://example.com"]),
            make_tag(&["support_encryption"]),
        ];
        let discovery = get_discovery_tags(&tags);
        assert_eq!(discovery.len(), 3);
        assert_eq!(tag_name(&discovery[0]), "about");
        assert_eq!(tag_name(&discovery[1]), "website");
        assert_eq!(tag_name(&discovery[2]), "support_encryption");
    }

    // ── learn_peer_capabilities ─────────────────────────────────────

    #[test]
    fn learn_peer_capabilities_all_present() {
        let tags = vec![
            make_tag(&["support_encryption"]),
            make_tag(&["support_encryption_ephemeral"]),
            make_tag(&["support_oversized_transfer"]),
            make_tag(&["support_open_stream"]),
        ];
        let caps = learn_peer_capabilities(&tags);
        assert!(caps.supports_encryption);
        assert!(caps.supports_ephemeral_encryption);
        assert!(caps.supports_oversized_transfer);
        assert!(caps.supports_open_stream);
    }

    #[test]
    fn learn_peer_capabilities_none_present() {
        let tags = vec![make_tag(&["name", "Server"])];
        let caps = learn_peer_capabilities(&tags);
        assert!(!caps.supports_encryption);
        assert!(!caps.supports_ephemeral_encryption);
        assert!(!caps.supports_oversized_transfer);
    }

    #[test]
    fn learn_peer_capabilities_partial() {
        let tags = vec![make_tag(&["support_encryption"])];
        let caps = learn_peer_capabilities(&tags);
        assert!(caps.supports_encryption);
        assert!(!caps.supports_ephemeral_encryption);
        assert!(!caps.supports_oversized_transfer);
        assert!(!caps.supports_open_stream);
    }

    #[test]
    fn learn_peer_capabilities_open_stream_only() {
        // A single-element `support_open_stream` tag flips only the open-stream
        // flag; multi-element variants of the same tag are ignored.
        let tags = vec![make_tag(&["support_open_stream"])];
        let caps = learn_peer_capabilities(&tags);
        assert!(caps.supports_open_stream);
        assert!(!caps.supports_encryption);

        let multi = vec![make_tag(&["support_open_stream", "extra"])];
        assert!(!learn_peer_capabilities(&multi).supports_open_stream);
    }

    #[test]
    fn learn_peer_capabilities_empty() {
        let caps = learn_peer_capabilities(&[]);
        assert_eq!(caps, PeerCapabilities::default());
    }

    #[test]
    fn learn_peer_capabilities_ignores_multi_value_capability_tags() {
        // Tags with values (e.g. ["support_encryption", "extra"]) are not
        // single-valued and should not be treated as capability flags.
        let tags = vec![
            make_tag(&["support_encryption", "yes"]),
            make_tag(&["support_encryption_ephemeral"]),
        ];
        let caps = learn_peer_capabilities(&tags);
        assert!(!caps.supports_encryption);
        assert!(caps.supports_ephemeral_encryption);
        assert!(!caps.supports_oversized_transfer);
    }

    // ── parse_discovered_peer_capabilities ──────────────────────────

    #[test]
    fn parse_discovered_peer_capabilities_filters_and_parses() {
        let tags = vec![
            Tag::public_key(Keys::generate().public_key()),
            Tag::event(EventId::all_zeros()),
            make_tag(&["support_encryption"]),
            make_tag(&["support_encryption_ephemeral"]),
            make_tag(&["name", "Test Server"]),
        ];
        let result = parse_discovered_peer_capabilities(&tags);

        // Routing tags filtered out
        assert_eq!(result.discovery_tags.len(), 3);

        // Capabilities parsed correctly
        assert!(result.capabilities.supports_encryption);
        assert!(result.capabilities.supports_ephemeral_encryption);
        assert!(!result.capabilities.supports_oversized_transfer);
    }

    #[test]
    fn parse_discovered_peer_capabilities_empty() {
        let result = parse_discovered_peer_capabilities(&[]);
        assert!(result.discovery_tags.is_empty());
        assert_eq!(result.capabilities, PeerCapabilities::default());
    }

    // ── extract_pmis (CEP-8) ────────────────────────────────────────

    #[test]
    fn extract_pmis_collects_in_order() {
        let tags = vec![
            make_tag(&["pmi", "bitcoin-lightning-bolt11"]),
            make_tag(&["support_encryption"]),
            make_tag(&["pmi", "cashu"]),
        ];
        assert_eq!(
            extract_pmis(&tags),
            vec!["bitcoin-lightning-bolt11", "cashu"]
        );
    }

    #[test]
    fn extract_pmis_empty_when_absent() {
        assert!(extract_pmis(&[]).is_empty());
        assert!(extract_pmis(&[make_tag(&["name", "Server"])]).is_empty());
    }

    #[test]
    fn extract_pmis_ignores_valueless_pmi() {
        // A bare `["pmi"]` carries no method id and is skipped.
        assert!(extract_pmis(&[make_tag(&["pmi"])]).is_empty());
    }

    // ── extract_payment_interaction (CEP-8) ─────────────────────────

    #[test]
    fn extract_payment_interaction_returns_raw_value() {
        let tags = vec![make_tag(&["payment_interaction", "explicit_gating"])];
        assert_eq!(
            extract_payment_interaction(&tags),
            Some("explicit_gating".to_string())
        );
    }

    #[test]
    fn extract_payment_interaction_none_when_absent() {
        assert_eq!(extract_payment_interaction(&[]), None);
        assert_eq!(
            extract_payment_interaction(&[make_tag(&["support_encryption"])]),
            None
        );
    }

    #[test]
    fn extract_payment_interaction_preserves_unknown_value() {
        // An unrecognized value must survive extraction so the negotiator can
        // distinguish it from an absent tag and downgrade to `transparent`.
        let tags = vec![make_tag(&["payment_interaction", "bogus"])];
        assert_eq!(
            extract_payment_interaction(&tags),
            Some("bogus".to_string())
        );
    }

    #[test]
    fn extract_payment_interaction_takes_first_of_many() {
        let tags = vec![
            make_tag(&["payment_interaction", "transparent"]),
            make_tag(&["payment_interaction", "explicit_gating"]),
        ];
        assert_eq!(
            extract_payment_interaction(&tags),
            Some("transparent".to_string())
        );
    }

    #[test]
    fn extract_payment_interaction_ignores_valueless_tag() {
        assert_eq!(
            extract_payment_interaction(&[make_tag(&["payment_interaction"])]),
            None
        );
    }

    #[test]
    fn extract_payment_interaction_skips_valueless_and_continues() {
        // A valueless tag must be skipped, not treated as the match. Stopping at the first tag
        // that merely has the right NAME would return `None` here and silently disable
        // negotiation for a client that sent both.
        let tags = vec![
            make_tag(&["payment_interaction"]),
            make_tag(&["payment_interaction", "explicit_gating"]),
        ];
        assert_eq!(
            extract_payment_interaction(&tags),
            Some("explicit_gating".to_string())
        );
    }

    // ── PeerCapabilities ────────────────────────────────────────────

    #[test]
    fn peer_capabilities_default_all_false() {
        let caps = PeerCapabilities::default();
        assert!(!caps.supports_encryption);
        assert!(!caps.supports_ephemeral_encryption);
        assert!(!caps.supports_oversized_transfer);
        assert!(!caps.supports_open_stream);
    }

    #[test]
    fn peer_capabilities_copy_semantics() {
        let caps = PeerCapabilities {
            supports_encryption: true,
            supports_ephemeral_encryption: true,
            supports_oversized_transfer: false,
            supports_open_stream: true,
        };
        let copy = caps;
        assert_eq!(caps, copy);
    }
}
