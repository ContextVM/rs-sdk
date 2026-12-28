//! CEP-75 transport key authorization on the server transport, end to end over
//! `MockRelayPool`, with a hand-built client that signs its own kind 25910
//! events and `authorization` tags.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use contextvm_sdk::core::authorization::{
    authorization_tag, build_authorization_event, AuthorizationMode,
};
use contextvm_sdk::core::constants::{CTXVM_MESSAGES_KIND, GIFT_WRAP_KIND};
use contextvm_sdk::core::types::{CapabilityExclusion, EncryptionMode};
use contextvm_sdk::encryption;
use contextvm_sdk::payments::fakes::{FakePaymentProcessor, FakePaymentProcessorOptions};
use contextvm_sdk::payments::types::PricedCapability;
use contextvm_sdk::payments::{with_server_payments, ServerPaymentsOptions};
use contextvm_sdk::relay::mock::MockRelayPool;
use contextvm_sdk::transport::oversized_transfer::{
    build_oversized_frames, OversizedSenderOptions,
};
use contextvm_sdk::transport::server::{
    InboundContext, InboundMiddleware, IncomingRequest, Next, NostrServerTransport,
    NostrServerTransportConfig, TransportAuthorizationConfig,
};
use contextvm_sdk::{JsonRpcMessage, RelayPoolTrait, ServerInfo};
use nostr_sdk::prelude::*;
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedReceiver;

const WAIT: Duration = Duration::from_secs(5);
const QUIET: Duration = Duration::from_millis(150);

struct Fx {
    server: NostrServerTransport,
    rx: UnboundedReceiver<IncomingRequest>,
    pool: Arc<MockRelayPool>,
    server_pubkey: PublicKey,
}

fn config(mode: AuthorizationMode) -> NostrServerTransportConfig {
    plain_config().with_authorization(TransportAuthorizationConfig::new(mode))
}

fn plain_config() -> NostrServerTransportConfig {
    let mut info = ServerInfo::default();
    info.name = Some("Weather".to_string());
    NostrServerTransportConfig::default()
        .with_encryption_mode(EncryptionMode::Optional)
        .with_server_info(info)
}

async fn start(config: NostrServerTransportConfig) -> Fx {
    start_with(config, |_| {}).await
}

async fn start_with(
    config: NostrServerTransportConfig,
    setup: impl FnOnce(&mut NostrServerTransport),
) -> Fx {
    let pool = Arc::new(MockRelayPool::new());
    let server_pubkey = pool.mock_public_key();
    let mut server =
        NostrServerTransport::with_relay_pool(config, pool.clone() as Arc<dyn RelayPoolTrait>)
            .await
            .expect("server transport");
    setup(&mut server);
    let rx = server.take_message_receiver().expect("rx");
    server.start().await.expect("start");
    tokio::time::sleep(Duration::from_millis(20)).await;
    Fx {
        server,
        rx,
        pool,
        server_pubkey,
    }
}

impl Fx {
    /// An `authorization` tag binding `transport` to `identity` at this server.
    fn grant(&self, identity: &Keys, transport: &Keys, lifetime: u64) -> Tag {
        self.grant_at(identity, transport, Timestamp::now(), lifetime)
    }

    fn grant_at(
        &self,
        identity: &Keys,
        transport: &Keys,
        created_at: Timestamp,
        lifetime: u64,
    ) -> Tag {
        let event = build_authorization_event(
            identity.public_key(),
            &self.server_pubkey,
            &transport.public_key(),
            created_at,
            lifetime,
            "test",
        )
        .sign_with_keys(identity)
        .expect("sign authorization");
        authorization_tag(&event)
    }

    fn event(&self, from: &Keys, message: &Value, extra: Vec<Tag>) -> Event {
        EventBuilder::new(Kind::Custom(CTXVM_MESSAGES_KIND), message.to_string())
            .tags(
                [Tag::public_key(self.server_pubkey)]
                    .into_iter()
                    .chain(extra),
            )
            .sign_with_keys(from)
            .expect("sign")
    }

    async fn send(&self, from: &Keys, message: Value, extra: Vec<Tag>) -> Event {
        let event = self.event(from, &message, extra);
        self.pool.publish_event(&event).await.expect("publish");
        event
    }

    async fn deliver(&mut self) -> IncomingRequest {
        tokio::time::timeout(WAIT, self.rx.recv())
            .await
            .expect("delivery timed out")
            .expect("channel open")
    }

    async fn assert_no_delivery(&mut self) {
        let got = tokio::time::timeout(QUIET, self.rx.recv()).await;
        assert!(got.is_err(), "unexpected delivery: {got:?}");
    }

    /// Server events `e`-tagging `request`.
    async fn replies(&self, request: &Event) -> Vec<Event> {
        let id = request.id.to_hex();
        self.pool
            .stored_events()
            .await
            .into_iter()
            .filter(|e| e.pubkey == self.server_pubkey)
            .filter(|e| {
                e.tags.iter().any(|t| {
                    let t = t.as_slice();
                    t.len() > 1 && t[0] == "e" && t[1] == id
                })
            })
            .collect()
    }

    async fn reply(&self, request: &Event) -> Event {
        let end = tokio::time::Instant::now() + WAIT;
        loop {
            if let Some(event) = self.replies(request).await.into_iter().next() {
                return event;
            }
            assert!(tokio::time::Instant::now() < end, "no reply");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The reply must be `-32044` with this reason.
    async fn assert_rejected(&self, request: &Event, reason: &str) -> Event {
        let reply = self.reply(request).await;
        let body: Value = serde_json::from_str(&reply.content).expect("json");
        assert_eq!(body["error"]["code"], -32044, "{body}");
        assert_eq!(body["error"]["message"], "Authorization Required");
        assert_eq!(body["error"]["data"]["reason"], reason, "{body}");
        reply
    }
}

fn request(id: u64) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/list" })
}

fn call(id: u64, tool: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": tool } })
}

fn auth_of(incoming: &IncomingRequest) -> Option<String> {
    let value = serde_json::to_value(&incoming.message).expect("json");
    let meta = value["params"]["_meta"]["authPubkey"]
        .as_str()
        .map(str::to_owned);
    assert_eq!(meta, incoming.auth_pubkey, "field and _meta must agree");
    meta
}

fn hex(keys: &Keys) -> Option<String> {
    Some(keys.public_key().to_hex())
}

fn has_tag(event: &Event, expected: &[&str]) -> bool {
    event.tags.iter().any(|t| t.as_slice() == expected)
}

#[tokio::test]
async fn unauthorized_request_is_rejected_with_discovery_and_no_session() {
    let mut fx = start(config(AuthorizationMode::Required)).await;
    let transport = Keys::generate();

    let sent = fx
        .send(
            &transport,
            json!({ "jsonrpc": "2.0", "id": 7, "method": "initialize", "params": {} }),
            vec![],
        )
        .await;

    let reply = fx.assert_rejected(&sent, "missing").await;
    let body: Value = serde_json::from_str(&reply.content).unwrap();
    assert_eq!(body["id"], 7);
    assert_eq!(body["error"]["data"]["max_lifetime"], 86_400);
    assert!(has_tag(&reply, &["name", "Weather"]));
    assert!(has_tag(&reply, &["support_authorization", "required"]));
    assert!(has_tag(&reply, &["support_encryption"]));
    // Not advertised unless the server sets one.
    assert!(!reply
        .tags
        .iter()
        .any(|t| t.as_slice()[0] == "authorization_max_lifetime"));
    assert!(fx
        .server
        .session_snapshot(&transport.public_key().to_hex())
        .await
        .is_none());
    fx.assert_no_delivery().await;
    fx.server.close().await.unwrap();
}

#[tokio::test]
async fn authorization_binds_the_key_for_later_messages() {
    let mut fx = start(config(AuthorizationMode::Required)).await;
    let (identity, transport) = (Keys::generate(), Keys::generate());

    // A forged identity is replaced, not trusted.
    let first = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "_meta": { "authPubkey": "forged" } }
    });
    let grant = fx.grant(&identity, &transport, 600);
    let sent = fx.send(&transport, first, vec![grant]).await;
    let incoming = fx.deliver().await;
    assert_eq!(auth_of(&incoming), hex(&identity));
    assert_eq!(incoming.client_pubkey, transport.public_key().to_hex());

    fx.server
        .send_response(
            &sent.id.to_hex(),
            serde_json::from_value(json!({ "jsonrpc": "2.0", "id": 1, "result": {} })).unwrap(),
        )
        .await
        .unwrap();
    let first_response = fx.reply(&sent).await;
    assert!(has_tag(
        &first_response,
        &["support_authorization", "required"]
    ));

    fx.send(&transport, request(2), vec![]).await;
    assert_eq!(auth_of(&fx.deliver().await), hex(&identity));

    fx.send(
        &transport,
        json!({ "jsonrpc": "2.0", "method": "notifications/roots/list_changed" }),
        vec![],
    )
    .await;
    assert_eq!(auth_of(&fx.deliver().await), hex(&identity));
    fx.server.close().await.unwrap();
}

#[tokio::test]
async fn allowlist_judges_the_identity() {
    let (identity, transport, stranger) = (Keys::generate(), Keys::generate(), Keys::generate());
    let mut fx = start(
        config(AuthorizationMode::Optional)
            .with_allowed_public_keys(vec![identity.public_key().to_hex()])
            .with_announced_server(true)
            .with_excluded_capabilities(vec![CapabilityExclusion {
                method: "ping".to_string(),
                name: None,
            }]),
    )
    .await;

    // Bound to an allowlisted identity: passes.
    let grant = fx.grant(&identity, &transport, 600);
    fx.send(&transport, request(1), vec![grant]).await;
    assert_eq!(auth_of(&fx.deliver().await), hex(&identity));

    // The identity signing directly is a direct identity.
    fx.send(&identity, request(2), vec![]).await;
    assert_eq!(auth_of(&fx.deliver().await), hex(&identity));

    // Unbound and unknown: can still authorize, so -32044.
    let other = Keys::generate();
    let sent = fx.send(&other, request(3), vec![]).await;
    fx.assert_rejected(&sent, "missing").await;

    // Excluded capabilities still pass, with no identity.
    fx.send(
        &other,
        json!({ "jsonrpc": "2.0", "id": 4, "method": "ping" }),
        vec![],
    )
    .await;
    assert_eq!(auth_of(&fx.deliver().await), None);

    // Authorized but not allowed is an application error, not -32044.
    let grant = fx.grant(&stranger, &other, 600);
    let sent = fx.send(&other, request(5), vec![grant]).await;
    let body: Value = serde_json::from_str(&fx.reply(&sent).await.content).unwrap();
    assert_eq!(body["error"]["code"], -32000);
    fx.assert_no_delivery().await;
    fx.server.close().await.unwrap();
}

#[tokio::test]
async fn invalid_authorizations_are_rejected_and_keep_the_binding() {
    let mut fx = start(config(AuthorizationMode::Optional)).await;
    let (identity, second, transport) = (Keys::generate(), Keys::generate(), Keys::generate());
    let grant = fx.grant(&identity, &transport, 600);
    fx.send(&transport, request(1), vec![grant.clone()]).await;
    fx.deliver().await;

    let stale = Timestamp::from(Timestamp::now().as_secs() - 700);
    let cases = [
        vec![fx.grant(&second, &transport, 600)], // identity switch
        vec![fx.grant(&identity, &Keys::generate(), 600)], // wrong cnf
        vec![fx.grant_at(&identity, &transport, stale, 3600)],
        vec![fx.grant(&identity, &transport, 90_000)], // too long
        vec![grant.clone(), grant],                    // two tags
    ];
    for (i, tags) in cases.into_iter().enumerate() {
        let sent = fx.send(&transport, request(10 + i as u64), tags).await;
        fx.assert_rejected(&sent, "invalid").await;
    }
    fx.assert_no_delivery().await;

    fx.send(&transport, request(20), vec![]).await;
    assert_eq!(auth_of(&fx.deliver().await), hex(&identity));
    fx.server.close().await.unwrap();
}

#[tokio::test]
async fn notifications_never_bind_or_get_replies() {
    let mut fx = start(config(AuthorizationMode::Required)).await;
    let (identity, transport) = (Keys::generate(), Keys::generate());
    let grant = fx.grant(&identity, &transport, 600);

    let dropped = fx
        .send(
            &transport,
            json!({ "jsonrpc": "2.0", "method": "notifications/roots/list_changed" }),
            vec![grant],
        )
        .await;
    fx.assert_no_delivery().await;

    // Cancelling something never accepted is dropped too.
    fx.send(
        &transport,
        json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 1 } }),
        vec![],
    )
    .await;
    fx.assert_no_delivery().await;

    fx.send(
        &transport,
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        vec![],
    )
    .await;
    assert_eq!(auth_of(&fx.deliver().await), None);

    assert!(fx.replies(&dropped).await.is_empty());
    let sent = fx.send(&transport, request(1), vec![]).await;
    fx.assert_rejected(&sent, "missing").await;
    fx.server.close().await.unwrap();
}

#[tokio::test]
async fn ended_bindings_stay_ended() {
    let mut fx = start(config(AuthorizationMode::Required)).await;
    let handle = fx.server.authorization_handle().expect("configured");
    let (identity, a, b) = (Keys::generate(), Keys::generate(), Keys::generate());

    let grant_a = fx.grant(&identity, &a, 600);
    let grant_b = fx.grant(&identity, &b, 600);
    for (keys, grant) in [(&a, grant_a.clone()), (&b, grant_b.clone())] {
        fx.send(keys, request(1), vec![grant]).await;
        fx.deliver().await;
    }
    assert_eq!(
        handle.bound_identity(&a.public_key()),
        Some(identity.public_key())
    );

    assert!(handle.end_binding(&a.public_key()));
    assert_eq!(handle.bound_identity(&a.public_key()), None);
    let sent = fx.send(&a, request(2), vec![]).await;
    fx.assert_rejected(&sent, "missing").await;
    let sent = fx.send(&a, request(3), vec![grant_a]).await;
    fx.assert_rejected(&sent, "invalid").await;

    assert_eq!(
        handle.end_bindings_for_identity(&identity.public_key()),
        vec![b.public_key()]
    );
    let sent = fx.send(&b, request(4), vec![grant_b]).await;
    fx.assert_rejected(&sent, "invalid").await;
    fx.assert_no_delivery().await;
    fx.server.close().await.unwrap();
}

#[tokio::test]
async fn accepted_requests_keep_their_identity_after_expiry() {
    let mut fx = start(config(AuthorizationMode::Required)).await;
    let (identity, transport) = (Keys::generate(), Keys::generate());
    let grant = fx.grant(&identity, &transport, 2);
    fx.send(
        &transport,
        json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": { "name": "slow", "_meta": { "progressToken": "p1" } }
        }),
        vec![grant],
    )
    .await;
    fx.deliver().await;
    tokio::time::sleep(Duration::from_millis(2_200)).await;

    let sent = fx.send(&transport, request(6), vec![]).await;
    fx.assert_rejected(&sent, "missing").await;

    for notification in [
        json!({ "jsonrpc": "2.0", "method": "notifications/progress",
                "params": { "progressToken": "p1", "progress": 1 } }),
        json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": { "requestId": 5 } }),
    ] {
        fx.send(&transport, notification, vec![]).await;
        assert_eq!(auth_of(&fx.deliver().await), hex(&identity));
    }

    // A token with no accepted request behind it gets nothing.
    fx.send(
        &transport,
        json!({ "jsonrpc": "2.0", "method": "notifications/progress",
                "params": { "progressToken": "other", "progress": 1 } }),
        vec![],
    )
    .await;
    fx.assert_no_delivery().await;
    fx.server.close().await.unwrap();
}

#[tokio::test]
async fn forged_identity_is_stripped_without_authorization() {
    let mut fx = start(plain_config()).await;
    let transport = Keys::generate();
    let grant = fx.grant(&Keys::generate(), &transport, 600);
    for message in [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                "params": { "_meta": { "authPubkey": "forged" } } }),
        json!({ "jsonrpc": "2.0", "method": "notifications/progress",
                "params": { "progressToken": "t", "_meta": { "authPubkey": "forged" } } }),
    ] {
        fx.send(&transport, message, vec![grant.clone()]).await;
        assert_eq!(auth_of(&fx.deliver().await), None);
    }
    assert!(fx.server.authorization_handle().is_none());
    fx.server.close().await.unwrap();
}

#[tokio::test]
async fn rejection_replies_are_rate_limited() {
    let mut fx = start(
        plain_config().with_authorization(
            TransportAuthorizationConfig::new(AuthorizationMode::Required)
                .with_max_lifetime_secs(600)
                .with_rejection_reply_limits(1, 10),
        ),
    )
    .await;
    let transport = Keys::generate();
    let first = fx.send(&transport, request(1), vec![]).await;
    let reply = fx.assert_rejected(&first, "missing").await;
    assert!(has_tag(&reply, &["authorization_max_lifetime", "600"]));
    let second = fx.send(&transport, request(2), vec![]).await;
    fx.assert_no_delivery().await;
    assert!(fx.replies(&second).await.is_empty());
    fx.server.close().await.unwrap();
}

#[tokio::test]
async fn encrypted_authorization_and_rejection() {
    let mut fx =
        start(config(AuthorizationMode::Required).with_encryption_mode(EncryptionMode::Required))
            .await;
    let (identity, transport) = (Keys::generate(), Keys::generate());

    let wrapped = |fx: &Fx, inner: Event| {
        let server = fx.server_pubkey;
        async move {
            encryption::gift_wrap_single_layer_with_kind(
                &Keys::generate(),
                &server,
                &serde_json::to_string(&inner).unwrap(),
                GIFT_WRAP_KIND,
            )
            .await
            .unwrap()
        }
    };

    let inner = fx.event(&transport, &request(1), vec![]);
    let inner_id = inner.id.to_hex();
    let outer = wrapped(&fx, inner).await;
    fx.pool.publish_event(&outer).await.unwrap();

    let end = tokio::time::Instant::now() + WAIT;
    let reply = loop {
        let found = fx.pool.stored_events().await.into_iter().find(|e| {
            e.kind == Kind::Custom(GIFT_WRAP_KIND)
                && e.tags.public_keys().any(|k| *k == transport.public_key())
        });
        if let Some(event) = found {
            break event;
        }
        assert!(tokio::time::Instant::now() < end, "no encrypted reply");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let plain = encryption::decrypt_gift_wrap_single_layer(&transport, &reply)
        .await
        .unwrap();
    let plain: Event = serde_json::from_str(&plain).unwrap();
    assert!(plain.content.contains("-32044"));
    assert!(plain.tags.iter().any(|t| {
        t.as_slice()
            .first()
            .is_some_and(|n| n == "e" && t.as_slice()[1] == inner_id)
    }));

    let grant = fx.grant(&identity, &transport, 600);
    let inner = fx.event(&transport, &request(2), vec![grant]);
    let outer = wrapped(&fx, inner).await;
    fx.pool.publish_event(&outer).await.unwrap();
    let incoming = fx.deliver().await;
    assert!(incoming.is_encrypted);
    assert_eq!(auth_of(&incoming), hex(&identity));
    fx.server.close().await.unwrap();
}

/// The identity and message a middleware was handed.
type Seen = Arc<Mutex<Vec<(Option<String>, Value)>>>;

/// Records what a middleware sees.
struct Spy(Seen);

#[async_trait]
impl InboundMiddleware for Spy {
    async fn handle(&self, message: JsonRpcMessage, ctx: &InboundContext, next: Next) -> bool {
        self.0.lock().unwrap().push((
            ctx.auth_pubkey.clone(),
            serde_json::to_value(&message).unwrap(),
        ));
        next.run(message).await
    }
}

#[tokio::test]
async fn middleware_sees_the_identity_and_the_request_as_sent() {
    let seen = Seen::default();
    let spy = Arc::clone(&seen);
    let mut fx = start_with(config(AuthorizationMode::Required), move |server| {
        server.add_inbound_middleware(Arc::new(Spy(spy)));
    })
    .await;
    let (identity, transport) = (Keys::generate(), Keys::generate());
    let grant = fx.grant(&identity, &transport, 600);
    fx.send(&transport, request(1), vec![grant]).await;
    assert_eq!(auth_of(&fx.deliver().await), hex(&identity));

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, hex(&identity));
    // No `params` invented before the handler: CEP-8 hashes the request as sent.
    assert!(seen[0].1.get("params").is_none());
    fx.server.close().await.unwrap();
}

#[tokio::test]
async fn authorization_is_checked_before_pricing() {
    let mut fx = start_with(config(AuthorizationMode::Required), |server| {
        let processor = Arc::new(FakePaymentProcessor::with_options(
            FakePaymentProcessorOptions {
                pmi: "fake".to_string(),
                verify_delay_ms: 50,
                create_delay_ms: 0,
                ttl: None,
            },
        ));
        let price = PricedCapability {
            method: "tools/call".to_string(),
            name: Some("paid".to_string()),
            amount: 21,
            max_amount: None,
            currency_unit: "sats".to_string(),
            description: None,
        };
        with_server_payments(
            server,
            ServerPaymentsOptions::new(vec![processor], vec![price]),
        )
        .unwrap();
    })
    .await;
    let (identity, transport) = (Keys::generate(), Keys::generate());

    let unauthorized = fx.send(&transport, call(1, "paid"), vec![]).await;
    fx.assert_rejected(&unauthorized, "missing").await;
    tokio::time::sleep(QUIET).await;
    assert_eq!(fx.replies(&unauthorized).await.len(), 1);

    let grant = fx.grant(&identity, &transport, 600);
    let paid = fx.send(&transport, call(2, "paid"), vec![grant]).await;
    assert_eq!(auth_of(&fx.deliver().await), hex(&identity));
    assert!(fx
        .replies(&paid)
        .await
        .iter()
        .any(|e| e.content.contains("payment_required")));
    fx.server.close().await.unwrap();
}

#[tokio::test]
async fn oversized_transfers_need_a_binding_at_the_start() {
    let mut fx = start(config(AuthorizationMode::Required)).await;
    let (identity, transport) = (Keys::generate(), Keys::generate());
    let payload = json!({
        "jsonrpc": "2.0", "id": 9, "method": "tools/call",
        "params": { "name": "big",
                    "_meta": { "progressToken": "big-1", "authPubkey": "forged" } }
    })
    .to_string();
    let mut options = OversizedSenderOptions::new("big-1").with_chunk_size(32);
    options.needs_accept_handshake = true;
    let frames = || {
        build_oversized_frames(&payload, &options)
            .unwrap()
            .into_ordered()
    };
    let wire = |frame| serde_json::to_value(JsonRpcMessage::Notification(frame)).unwrap();

    // Unauthorized: not accepted, not reassembled.
    let mut sent = Vec::new();
    for frame in frames() {
        sent.push(fx.send(&transport, wire(frame), vec![]).await);
    }
    fx.assert_no_delivery().await;
    for event in &sent {
        assert!(fx.replies(event).await.is_empty());
    }

    // Accepted while bound: finishes under that identity after expiry.
    let grant = fx.grant(&identity, &transport, 2);
    fx.send(&transport, request(1), vec![grant]).await;
    fx.deliver().await;
    let mut all = frames().into_iter();
    fx.send(&transport, wire(all.next().unwrap()), vec![]).await;
    tokio::time::sleep(Duration::from_millis(2_200)).await;
    for frame in all {
        fx.send(&transport, wire(frame), vec![]).await;
    }
    let incoming = fx.deliver().await;
    assert_eq!(incoming.message.method(), Some("tools/call"));
    assert_eq!(auth_of(&incoming), hex(&identity));
    fx.server.close().await.unwrap();
}

/// Fragments of a `tools/call`, each re-labelled with `method`.
fn frames_as(method: &str, token: &str, extra: Value) -> Vec<Value> {
    let payload = json!({
        "jsonrpc": "2.0", "id": 9, "method": "tools/call",
        "params": { "name": "big", "_meta": { "progressToken": token } }
    })
    .to_string();
    let mut options = OversizedSenderOptions::new(token).with_chunk_size(32);
    options.needs_accept_handshake = true;
    build_oversized_frames(&payload, &options)
        .unwrap()
        .into_ordered()
        .into_iter()
        .map(|frame| {
            let mut wire = serde_json::to_value(JsonRpcMessage::Notification(frame)).unwrap();
            wire["method"] = json!(method);
            for (key, value) in extra.as_object().expect("object") {
                wire["params"][key] = value.clone();
            }
            wire
        })
        .collect()
}

#[tokio::test]
async fn relabelled_fragments_do_not_bypass_authorization() {
    let mut fx = start(config(AuthorizationMode::Required)).await;
    let transport = Keys::generate();
    for frame in frames_as("notifications/initialized", "big-1", json!({})) {
        fx.send(&transport, frame, vec![]).await;
    }
    fx.assert_no_delivery().await;
    fx.server.close().await.unwrap();
}

#[tokio::test]
async fn fragments_cannot_ride_an_exempt_request() {
    let mut fx = start(
        plain_config().with_authorization(
            TransportAuthorizationConfig::new(AuthorizationMode::Required)
                .with_requires_authorization(|m| m.method() == Some("tools/call")),
        ),
    )
    .await;
    let transport = Keys::generate();
    fx.send(&transport, request(5), vec![]).await;
    fx.deliver().await;
    for frame in frames_as(
        "notifications/cancelled",
        "big-1",
        json!({ "requestId": 5 }),
    ) {
        fx.send(&transport, frame, vec![]).await;
    }
    fx.assert_no_delivery().await;
    fx.server.close().await.unwrap();
}

#[tokio::test]
async fn a_reassembled_request_never_loses_the_identity_it_needs() {
    let mut fx = start(
        plain_config().with_authorization(
            TransportAuthorizationConfig::new(AuthorizationMode::Required)
                .with_requires_authorization(|m| m.method() == Some("tools/call")),
        ),
    )
    .await;
    let (identity, transport) = (Keys::generate(), Keys::generate());
    let grant = fx.grant(&identity, &transport, 2);
    fx.send(&transport, request(1), vec![grant]).await;
    fx.deliver().await;

    let mut frames = frames_as("notifications/progress", "big-1", json!({})).into_iter();
    fx.send(&transport, frames.next().unwrap(), vec![]).await;
    tokio::time::sleep(Duration::from_millis(2_200)).await;
    // An exempt request reusing the token overwrites what was recorded for it.
    let ping = json!({ "jsonrpc": "2.0", "id": 2, "method": "ping",
                       "params": { "_meta": { "progressToken": "big-1" } } });
    fx.send(&transport, ping, vec![]).await;
    fx.deliver().await;
    for frame in frames {
        fx.send(&transport, frame, vec![]).await;
    }
    fx.assert_no_delivery().await;
    fx.server.close().await.unwrap();
}

#[tokio::test]
async fn relabelled_fragments_do_not_bypass_an_allowlist() {
    let allowed = vec![Keys::generate().public_key().to_hex()];
    for base in [plain_config(), config(AuthorizationMode::Optional)] {
        let mut fx = start(base.with_allowed_public_keys(allowed.clone())).await;
        let stranger = Keys::generate();
        for frame in frames_as("notifications/initialized", "big-1", json!({})) {
            fx.send(&stranger, frame, vec![]).await;
        }
        fx.assert_no_delivery().await;
        fx.server.close().await.unwrap();
    }
}

#[tokio::test]
async fn an_authorization_without_the_type_claim_is_rejected() {
    let identity = Keys::generate();
    let server = Keys::generate().public_key();
    let transport = Keys::generate().public_key();
    let now = Timestamp::now();
    let exp = (now.as_secs() + 600).to_string();
    let event = EventBuilder::new(Kind::Custom(27519), "")
        .tags(
            [
                ["aud".to_string(), server.to_hex()],
                ["cnf".to_string(), transport.to_hex()],
                ["exp".to_string(), exp],
            ]
            .map(|tag| Tag::parse(tag).expect("tag")),
        )
        .custom_created_at(now)
        .sign_with_keys(&identity)
        .expect("sign");
    let result = contextvm_sdk::core::authorization::verify_authorization_event(
        &event,
        &contextvm_sdk::core::authorization::AuthorizationVerificationParams {
            server_pubkey: server,
            transport_pubkey: transport,
            now,
            max_lifetime_secs: 86_400,
        },
    );
    assert_eq!(
        result,
        Err(contextvm_sdk::core::authorization::AuthorizationVerificationError::Type)
    );
}
