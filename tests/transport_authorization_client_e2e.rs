//! CEP-75 transport key authorization on the client transport, end to end
//! against the real server transport over a linked `MockRelayPool` pair.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use contextvm_sdk::core::authorization::{AuthorizationMode, AUTHORIZATION_REQUIRED_ERROR_CODE};
use contextvm_sdk::core::types::EncryptionMode;
use contextvm_sdk::payments::fakes::{FakePaymentProcessor, FakePaymentProcessorOptions};
use contextvm_sdk::payments::types::PricedCapability;
use contextvm_sdk::payments::{
    with_client_payments, with_server_payments, ClientPaymentsOptions, ServerPaymentsOptions,
};
use contextvm_sdk::relay::mock::MockRelayPool;
use contextvm_sdk::transport::client::{
    ClientAuthorizationConfig, NostrClientTransport, NostrClientTransportConfig,
};
use contextvm_sdk::transport::oversized_transfer::OversizedTransferConfig;
use contextvm_sdk::transport::server::{
    NostrServerTransport, NostrServerTransportConfig, TransportAuthorizationConfig,
    TransportAuthorizationHandle,
};
use contextvm_sdk::{
    JsonRpcError, JsonRpcErrorResponse, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest,
    JsonRpcResponse, RelayPoolTrait, ServerInfo,
};
use nostr_sdk::prelude::*;
use nostr_sdk::signer::{SignerBackend, SignerError};
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedReceiver;

const WAIT: Duration = Duration::from_secs(8);
const QUIET: Duration = Duration::from_millis(300);

/// A signer that counts prompts and can be slow or refuse.
#[derive(Debug, Clone)]
struct TestSigner {
    keys: Keys,
    prompts: Arc<AtomicUsize>,
    delay: Duration,
    /// Errors returned, one per prompt, before signing succeeds.
    errors: Arc<Mutex<Vec<&'static str>>>,
    contents: Arc<Mutex<Vec<String>>>,
}

impl TestSigner {
    fn new() -> Self {
        Self {
            keys: Keys::generate(),
            prompts: Arc::default(),
            delay: Duration::ZERO,
            errors: Arc::default(),
            contents: Arc::default(),
        }
    }

    fn slow(delay: Duration) -> Self {
        Self {
            delay,
            ..Self::new()
        }
    }

    fn failing(error: &'static str) -> Self {
        let signer = Self::new();
        signer.errors.lock().unwrap().push(error);
        signer
    }

    fn prompts(&self) -> usize {
        self.prompts.load(Ordering::SeqCst)
    }

    fn identity(&self) -> String {
        self.keys.public_key().to_hex()
    }
}

impl NostrSigner for TestSigner {
    fn backend(&self) -> SignerBackend<'_> {
        SignerBackend::Custom("test".into())
    }

    fn get_public_key(&self) -> BoxedFuture<'_, Result<PublicKey, SignerError>> {
        Box::pin(async move { Ok(self.keys.public_key()) })
    }

    fn sign_event(&self, unsigned: UnsignedEvent) -> BoxedFuture<'_, Result<Event, SignerError>> {
        Box::pin(async move {
            self.prompts.fetch_add(1, Ordering::SeqCst);
            self.contents.lock().unwrap().push(unsigned.content.clone());
            tokio::time::sleep(self.delay).await;
            if let Some(error) = self.errors.lock().unwrap().pop() {
                return Err(SignerError::from(error));
            }
            unsigned
                .sign_with_keys(&self.keys)
                .map_err(|error| SignerError::from(error.to_string()))
        })
    }

    fn nip04_encrypt<'a>(
        &'a self,
        public_key: &'a PublicKey,
        content: &'a str,
    ) -> BoxedFuture<'a, Result<String, SignerError>> {
        self.keys.nip04_encrypt(public_key, content)
    }

    fn nip04_decrypt<'a>(
        &'a self,
        public_key: &'a PublicKey,
        content: &'a str,
    ) -> BoxedFuture<'a, Result<String, SignerError>> {
        self.keys.nip04_decrypt(public_key, content)
    }

    fn nip44_encrypt<'a>(
        &'a self,
        public_key: &'a PublicKey,
        content: &'a str,
    ) -> BoxedFuture<'a, Result<String, SignerError>> {
        self.keys.nip44_encrypt(public_key, content)
    }

    fn nip44_decrypt<'a>(
        &'a self,
        public_key: &'a PublicKey,
        payload: &'a str,
    ) -> BoxedFuture<'a, Result<String, SignerError>> {
        self.keys.nip44_decrypt(public_key, payload)
    }
}

/// What the server application was handed.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
}

struct Fx {
    client: NostrClientTransport,
    rx: UnboundedReceiver<JsonRpcMessage>,
    seen: Arc<Mutex<Vec<Seen>>>,
    bindings: Option<TransportAuthorizationHandle>,
    client_pubkey: PublicKey,
    relay: Arc<MockRelayPool>,
}

struct Setup {
    server: NostrServerTransportConfig,
    client: NostrClientTransportConfig,
    server_payments: Option<ServerPaymentsOptions>,
    client_payments: bool,
    /// The server application answers `ping` with `-32601`.
    no_ping: bool,
}

fn server_config(authorization: TransportAuthorizationConfig) -> NostrServerTransportConfig {
    let mut info = ServerInfo::default();
    info.name = Some("Weather".to_string());
    NostrServerTransportConfig::default()
        .with_server_info(info)
        .with_authorization(authorization)
}

fn required() -> TransportAuthorizationConfig {
    TransportAuthorizationConfig::new(AuthorizationMode::Required)
}

/// `required` mode, but only `tools/call` needs an identity.
fn tools_only() -> TransportAuthorizationConfig {
    required().with_requires_authorization(|message| message.method() == Some("tools/call"))
}

fn setup(signer: &TestSigner) -> Setup {
    Setup {
        server: server_config(required()),
        client: NostrClientTransportConfig::default()
            .with_authorization(ClientAuthorizationConfig::new(signer.clone())),
        server_payments: None,
        client_payments: false,
        no_ping: false,
    }
}

impl Setup {
    fn authorization(
        mut self,
        change: impl FnOnce(ClientAuthorizationConfig) -> ClientAuthorizationConfig,
    ) -> Self {
        self.client.authorization = self.client.authorization.map(change);
        self
    }

    async fn start(self) -> Fx {
        let (client_pool, server_pool) = MockRelayPool::create_pair();
        let server_pubkey = server_pool.mock_public_key().to_hex();
        let client_pubkey = client_pool.mock_public_key();
        let server_pool = Arc::new(server_pool);
        let relay = server_pool.clone();

        let mut server = NostrServerTransport::with_relay_pool(
            self.server,
            server_pool as Arc<dyn RelayPoolTrait>,
        )
        .await
        .expect("server transport");
        if let Some(options) = self.server_payments {
            with_server_payments(&mut server, options).expect("server payments");
        }
        let bindings = server.authorization_handle();
        let mut server_rx = server.take_message_receiver().expect("server rx");
        server.start().await.expect("server start");

        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let log = seen.clone();
        let no_ping = self.no_ping;
        tokio::spawn(async move {
            while let Some(incoming) = server_rx.recv().await {
                let JsonRpcMessage::Request(request) = &incoming.message else {
                    continue;
                };
                log.lock().unwrap().push(Seen {
                    method: request.method.clone(),
                });
                let response = if no_ping && request.method == "ping" {
                    JsonRpcMessage::ErrorResponse(JsonRpcErrorResponse {
                        jsonrpc: "2.0".to_string(),
                        id: request.id.clone(),
                        error: JsonRpcError {
                            code: -32601,
                            message: "Method not found".to_string(),
                            data: None,
                        },
                    })
                } else {
                    JsonRpcMessage::Response(JsonRpcResponse {
                        jsonrpc: "2.0".to_string(),
                        id: request.id.clone(),
                        result: json!({ "identity": incoming.auth_pubkey }),
                    })
                };
                server
                    .send_response(&incoming.event_id, response)
                    .await
                    .expect("respond");
            }
        });

        let mut client = NostrClientTransport::with_relay_pool(
            self.client
                .with_server_pubkey(server_pubkey)
                .with_relay_urls(vec!["wss://mock.relay".to_string()]),
            Arc::new(client_pool),
        )
        .await
        .expect("client transport");
        if self.client_payments {
            with_client_payments(&mut client, ClientPaymentsOptions::new())
                .expect("client payments");
        }
        let rx = client.take_message_receiver().expect("client rx");
        client.start().await.expect("client start");
        tokio::time::sleep(Duration::from_millis(30)).await;

        Fx {
            client,
            rx,
            seen,
            bindings,
            client_pubkey,
            relay,
        }
    }
}

fn request(id: u64, method: &str) -> JsonRpcMessage {
    JsonRpcMessage::Request(JsonRpcRequest {
        jsonrpc: "2.0".to_string(),
        id: json!(id),
        method: method.to_string(),
        params: None,
    })
}

fn call(id: u64) -> JsonRpcMessage {
    request(id, "tools/call")
}

impl Fx {
    async fn send(&self, message: JsonRpcMessage) {
        self.client.send(&message).await.expect("send");
    }

    async fn recv(&mut self) -> Value {
        let message = tokio::time::timeout(WAIT, self.rx.recv())
            .await
            .expect("response timed out")
            .expect("channel open");
        serde_json::to_value(message).expect("json")
    }

    async fn roundtrip(&mut self, message: JsonRpcMessage) -> Value {
        self.send(message).await;
        self.recv().await
    }

    async fn assert_quiet(&mut self) {
        let got = tokio::time::timeout(QUIET, self.rx.recv()).await;
        assert!(got.is_err(), "unexpected message: {got:?}");
    }

    fn methods(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.method.clone())
            .collect()
    }
}

#[track_caller]
fn assert_authorized(response: &Value, id: u64, signer: &TestSigner) {
    assert_eq!(response["id"], id, "{response}");
    assert_eq!(
        response["result"]["identity"],
        signer.identity(),
        "{response}"
    );
}

#[track_caller]
fn assert_rejected(response: &Value, id: u64) {
    assert_eq!(response["id"], id, "{response}");
    assert_eq!(
        response["error"]["code"], AUTHORIZATION_REQUIRED_ERROR_CODE,
        "{response}"
    );
}

#[tokio::test]
async fn authorizes_after_rejection_and_retries_with_the_callers_id() {
    let signer = TestSigner::new();
    let mut fx = setup(&signer).start().await;

    let response = fx.roundtrip(call(7)).await;
    assert_authorized(&response, 7, &signer);
    assert_eq!(signer.prompts(), 1);
    assert_eq!(fx.methods(), ["ping", "tools/call"]);
    assert_eq!(
        fx.client.server_authorization_support(),
        Some(AuthorizationMode::Required)
    );
    let content = signer.contents.lock().unwrap()[0].clone();
    assert!(content.contains("\"Weather\""), "{content}");

    // The binding is used by later requests without another prompt.
    let response = fx.roundtrip(call(8)).await;
    assert_authorized(&response, 8, &signer);
    assert_eq!(signer.prompts(), 1);
}

#[tokio::test]
async fn without_configuration_the_rejection_reaches_the_caller() {
    let signer = TestSigner::new();
    let mut plain = setup(&signer);
    plain.client.authorization = None;
    let mut fx = plain.start().await;

    assert_rejected(&fx.roundtrip(call(1)).await, 1);
    assert!(fx.client.authorization_handle().is_none());
}

#[tokio::test]
async fn proactive_authorizes_before_the_first_request() {
    let signer = TestSigner::new();
    // Plaintext, so that the wire can be inspected for rejections.
    let mut proactive =
        setup(&signer).authorization(|a| a.with_proactive(true).with_allow_plaintext(true));
    proactive.client = proactive
        .client
        .with_encryption_mode(EncryptionMode::Disabled);
    proactive.server = proactive
        .server
        .with_encryption_mode(EncryptionMode::Disabled);
    let mut fx = proactive.start().await;

    let response = fx.roundtrip(call(1)).await;
    assert_authorized(&response, 1, &signer);
    assert_eq!(fx.methods(), ["ping", "tools/call"]);
    let rejected = fx
        .relay
        .stored_events()
        .await
        .iter()
        .any(|e| e.content.contains("-32044"));
    assert!(!rejected, "proactive mode must not be rejected first");
}

#[tokio::test]
async fn a_refusal_stops_prompting_until_authorize_is_called() {
    let signer = TestSigner::failing("user rejected the request");
    let mut fx = setup(&signer).start().await;

    assert_rejected(&fx.roundtrip(call(1)).await, 1);
    assert_rejected(&fx.roundtrip(call(2)).await, 2);
    assert_eq!(signer.prompts(), 1);
    assert!(fx.methods().is_empty());

    let handle = fx.client.authorization_handle().expect("configured");
    handle.authorize().await.expect("authorize");
    assert!(handle.has_authorization());
    assert_authorized(&fx.roundtrip(call(3)).await, 3, &signer);
    assert_eq!(signer.prompts(), 2);
}

#[tokio::test]
async fn a_server_without_ping_still_confirms_the_binding() {
    let signer = TestSigner::new();
    let mut s = setup(&signer);
    s.no_ping = true;
    let fx = s.start().await;

    let handle = fx.client.authorization_handle().expect("configured");
    handle.authorize().await.expect("authorize");
    assert!(handle.has_authorization());
}

#[tokio::test]
async fn other_signer_failures_pause_prompts() {
    let signer = TestSigner::failing("bunker unreachable");
    let mut fx = setup(&signer).start().await;

    assert_rejected(&fx.roundtrip(call(1)).await, 1);
    assert_rejected(&fx.roundtrip(call(2)).await, 2);
    assert_eq!(signer.prompts(), 1);
}

#[tokio::test]
async fn concurrent_rejections_share_one_prompt() {
    let signer = TestSigner::slow(Duration::from_millis(300));
    let mut fx = setup(&signer).start().await;

    for id in 1..=5 {
        fx.send(call(id)).await;
    }
    let mut ids = Vec::new();
    for _ in 1..=5 {
        let response = fx.recv().await;
        assert_eq!(response["result"]["identity"], signer.identity());
        ids.push(response["id"].as_u64().unwrap());
    }
    ids.sort_unstable();
    assert_eq!(ids, [1, 2, 3, 4, 5]);
    assert_eq!(signer.prompts(), 1);
    assert_eq!(fx.methods().iter().filter(|m| *m == "ping").count(), 1);
}

#[tokio::test]
async fn a_slow_signer_does_not_block_other_traffic_and_close_cancels() {
    let signer = TestSigner::slow(Duration::from_secs(600));
    let mut s = setup(&signer);
    s.server = server_config(tools_only());
    let mut fx = s.start().await;

    fx.send(call(1)).await;
    let response = fx.roundtrip(request(2, "tools/list")).await;
    assert_eq!(response["id"], 2, "{response}");
    assert_eq!(signer.prompts(), 1);

    let handle = fx.client.authorization_handle().expect("configured");
    tokio::time::timeout(WAIT, fx.client.close())
        .await
        .expect("close must not wait for the signer")
        .expect("close");
    assert!(handle.authorize().await.is_err());
    // The channel closes: nothing keeps a sender alive.
    let end = tokio::time::timeout(WAIT, fx.rx.recv())
        .await
        .expect("channel must close");
    assert!(end.is_none(), "{end:?}");
}

#[tokio::test]
async fn a_cancelled_request_is_not_resent() {
    let signer = TestSigner::slow(Duration::from_millis(300));
    let mut fx = setup(&signer).start().await;

    fx.send(call(1)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    fx.send(JsonRpcMessage::Notification(JsonRpcNotification {
        jsonrpc: "2.0".to_string(),
        method: "notifications/cancelled".to_string(),
        params: Some(json!({ "requestId": 1 })),
    }))
    .await;

    fx.assert_quiet().await;
    fx.assert_quiet().await;
    assert_eq!(fx.methods(), ["ping"]);
}

#[tokio::test]
async fn renews_an_old_binding_in_the_background() {
    let signer = TestSigner::new();
    let mut fx = setup(&signer)
        .authorization(|a| a.with_lifetime_secs(5))
        .start()
        .await;

    assert_authorized(&fx.roundtrip(call(1)).await, 1, &signer);
    assert_authorized(&fx.roundtrip(call(2)).await, 2, &signer);
    assert_eq!(signer.prompts(), 1);

    tokio::time::sleep(Duration::from_millis(4100)).await;
    assert_authorized(&fx.roundtrip(call(3)).await, 3, &signer);
    tokio::time::sleep(QUIET).await;
    assert_eq!(signer.prompts(), 2);

    // Past the first expiry, the renewed binding still holds.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_authorized(&fx.roundtrip(call(4)).await, 4, &signer);
    assert_eq!(signer.prompts(), 2);
}

#[tokio::test]
async fn reauthorizes_after_the_server_ends_the_binding() {
    let signer = TestSigner::new();
    let mut fx = setup(&signer).start().await;
    assert_authorized(&fx.roundtrip(call(1)).await, 1, &signer);

    let bindings = fx.bindings.clone().expect("configured");
    assert!(bindings.end_binding(&fx.client_pubkey));
    // An authorization signed in the same second as the end is refused.
    tokio::time::sleep(Duration::from_millis(1100)).await;

    assert_authorized(&fx.roundtrip(call(2)).await, 2, &signer);
    assert_eq!(signer.prompts(), 2);
}

#[tokio::test]
async fn never_sends_the_authorization_unencrypted_by_default() {
    for allow in [false, true] {
        let signer = TestSigner::new();
        let mut s = setup(&signer).authorization(|a| a.with_allow_plaintext(allow));
        s.client = s.client.with_encryption_mode(EncryptionMode::Disabled);
        s.server = s.server.with_encryption_mode(EncryptionMode::Disabled);
        let mut fx = s.start().await;

        let response = fx.roundtrip(call(1)).await;
        let sent_tag = fx.relay.stored_events().await.iter().any(|event| {
            event
                .tags
                .iter()
                .any(|t| t.as_slice().first().map(String::as_str) == Some("authorization"))
        });
        assert_eq!(sent_tag, allow);
        if allow {
            assert_authorized(&response, 1, &signer);
        } else {
            assert_rejected(&response, 1);
            assert_eq!(signer.prompts(), 0);
        }
    }
}

#[tokio::test]
async fn stateless_client_authorizes_on_its_first_wire_request() {
    let signer = TestSigner::new();
    let mut s = setup(&signer);
    s.client = s.client.with_stateless(true);
    let mut fx = s.start().await;

    let initialize = fx.roundtrip(request(1, "initialize")).await;
    assert_eq!(initialize["id"], 1);
    assert_eq!(signer.prompts(), 0);
    assert_authorized(&fx.roundtrip(call(2)).await, 2, &signer);
}

#[tokio::test]
async fn establishes_a_binding_before_fragmenting_a_request() {
    let oversized = OversizedTransferConfig::default()
        .with_threshold(4_000)
        .with_chunk_size(1_000);
    // Nothing has been heard from the server, so the client has to ask first.
    let signer = TestSigner::new();
    let mut s = setup(&signer);
    s.client = s.client.with_oversized_transfer(oversized.clone());
    s.server = s.server.with_oversized_transfer(oversized);
    let mut fx = s.start().await;

    let response = fx
        .roundtrip(JsonRpcMessage::Request(JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: json!(1),
            method: "tools/call".to_string(),
            params: Some(json!({
                "name": "big",
                "arguments": { "blob": "x".repeat(12_000) },
                "_meta": { "progressToken": 1 },
            })),
        }))
        .await;
    // Progress for the transfer may come first.
    let mut response = response;
    while response.get("id").is_none() {
        response = fx.recv().await;
    }
    assert_authorized(&response, 1, &signer);
    assert_eq!(signer.prompts(), 1);
}

#[tokio::test]
async fn a_priced_tool_behind_authorization_is_paid_once() {
    let signer = TestSigner::new();
    let mut s = setup(&signer);
    s.server_payments = Some(ServerPaymentsOptions::new(
        vec![Arc::new(FakePaymentProcessor::with_options(
            FakePaymentProcessorOptions {
                pmi: "fake".to_string(),
                verify_delay_ms: 100,
                create_delay_ms: 0,
                ttl: None,
            },
        ))],
        vec![PricedCapability {
            method: "tools/call".to_string(),
            name: None,
            amount: 1,
            max_amount: None,
            currency_unit: "sats".to_string(),
            description: None,
        }],
    ));
    let mut fx = s.start().await;

    fx.send(call(1)).await;
    let mut response = fx.recv().await;
    while response.get("id").is_none() {
        response = fx.recv().await;
    }
    assert_authorized(&response, 1, &signer);
    assert_eq!(signer.prompts(), 1);
}

/// An allowlist lists identities, so a throwaway transport key passes once bound.
#[tokio::test]
async fn an_allowlisted_identity_passes_with_any_transport_key() {
    let signer = TestSigner::new();
    let mut s = setup(&signer);
    s.server = s.server.with_allowed_public_keys(vec![signer.identity()]);
    let mut fx = s.start().await;

    assert_authorized(&fx.roundtrip(call(1)).await, 1, &signer);
}

/// A server that keeps rejecting, to check that a request is retried only once.
#[tokio::test]
async fn retries_a_request_only_once() {
    let (client_pool, server_pool) = MockRelayPool::create_pair();
    let server_keys = server_pool.mock_keys();
    let server_pool = Arc::new(server_pool);
    let relay = server_pool.clone();
    let mut notifications = server_pool.notifications();
    server_pool
        .subscribe(vec![Filter::new()])
        .await
        .expect("subscribe");
    let rejected = Arc::new(AtomicUsize::new(0));
    let count = rejected.clone();
    let server_pubkey = server_keys.public_key();
    tokio::spawn(async move {
        while let Ok(notification) = notifications.recv().await {
            let RelayPoolNotification::Event { event, .. } = notification else {
                continue;
            };
            if event.pubkey == server_keys.public_key() {
                continue;
            }
            let body: Value = serde_json::from_str(&event.content).expect("json");
            let reply = if body["method"] == "ping" {
                json!({ "jsonrpc": "2.0", "id": body["id"], "result": {} })
            } else {
                count.fetch_add(1, Ordering::SeqCst);
                json!({ "jsonrpc": "2.0", "id": body["id"], "error": {
                    "code": AUTHORIZATION_REQUIRED_ERROR_CODE,
                    "message": "Authorization Required",
                    "data": { "reason": "missing" },
                }})
            };
            let reply = EventBuilder::new(Kind::Custom(25910), reply.to_string())
                .tags([Tag::public_key(event.pubkey), Tag::event(event.id)])
                .sign_with_keys(&server_keys)
                .expect("sign");
            relay.publish_event(&reply).await.expect("publish");
        }
    });

    let signer = TestSigner::new();
    let mut client = NostrClientTransport::with_relay_pool(
        NostrClientTransportConfig::default()
            .with_server_pubkey(server_pubkey.to_hex())
            .with_relay_urls(vec!["wss://mock.relay".to_string()])
            .with_encryption_mode(EncryptionMode::Disabled)
            .with_authorization(
                ClientAuthorizationConfig::new(signer.clone()).with_allow_plaintext(true),
            ),
        Arc::new(client_pool),
    )
    .await
    .expect("client");
    let mut rx = client.take_message_receiver().expect("rx");
    client.start().await.expect("start");
    tokio::time::sleep(Duration::from_millis(30)).await;

    for id in [1, 2] {
        client.send(&call(id)).await.expect("send");
        let message = tokio::time::timeout(WAIT, rx.recv())
            .await
            .expect("timed out")
            .expect("open");
        assert_rejected(&serde_json::to_value(message).expect("json"), id);
    }
    // The first request was sent twice; the second once, with prompting paused.
    assert_eq!(rejected.load(Ordering::SeqCst), 3);
    assert_eq!(signer.prompts(), 1);
}
