//! A signed request is acted on once, and only while it is fresh.

use std::sync::Arc;
use std::time::Duration;

use contextvm_sdk::core::constants::CTXVM_MESSAGES_KIND;
use contextvm_sdk::core::types::EncryptionMode;
use contextvm_sdk::encryption::gift_wrap_single_layer;
use contextvm_sdk::relay::mock::MockRelayPool;
use contextvm_sdk::transport::server::{
    IncomingRequest, NostrServerTransport, NostrServerTransportConfig,
};
use contextvm_sdk::RelayPoolTrait;
use nostr_sdk::prelude::*;
use tokio::sync::mpsc::UnboundedReceiver;

async fn server(
    pool: &MockRelayPool,
    mode: EncryptionMode,
) -> (NostrServerTransport, UnboundedReceiver<IncomingRequest>) {
    let mut server = NostrServerTransport::with_relay_pool(
        NostrServerTransportConfig::default().with_encryption_mode(mode),
        Arc::new(pool.linked_with_keys(pool.mock_keys())) as Arc<dyn RelayPoolTrait>,
    )
    .await
    .expect("create server");
    let rx = server.take_message_receiver().expect("rx");
    server.start().await.expect("start");
    tokio::time::sleep(Duration::from_millis(100)).await;
    (server, rx)
}

fn request(client: &Keys, to: PublicKey, kind: u16, created_at: Timestamp) -> Event {
    let content = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "transfer" }
    });
    EventBuilder::new(Kind::Custom(kind), content.to_string())
        .tags([Tag::public_key(to)])
        .custom_created_at(created_at)
        .sign_with_keys(client)
        .expect("sign")
}

async fn wrap(inner: &Event, to: PublicKey) -> Event {
    gift_wrap_single_layer(&Keys::generate(), &to, &inner.as_json())
        .await
        .expect("wrap")
}

async fn delivered(
    pool: &MockRelayPool,
    rx: &mut UnboundedReceiver<IncomingRequest>,
    event: &Event,
) -> bool {
    pool.publish_event(event).await.expect("publish");
    tokio::time::timeout(Duration::from_millis(300), rx.recv())
        .await
        .is_ok_and(|message| message.is_some())
}

fn seconds_ago(seconds: u64) -> Timestamp {
    Timestamp::from(Timestamp::now().as_secs() - seconds)
}

#[tokio::test]
async fn a_rewrapped_request_is_not_run_again() {
    let pool = MockRelayPool::new();
    let pk = pool.mock_public_key();
    let (_server, mut rx) = server(&pool, EncryptionMode::Required).await;
    let inner = request(&Keys::generate(), pk, CTXVM_MESSAGES_KIND, Timestamp::now());

    assert!(delivered(&pool, &mut rx, &wrap(&inner, pk).await).await);
    assert!(!delivered(&pool, &mut rx, &wrap(&inner, pk).await).await);
}

#[tokio::test]
async fn a_plaintext_request_cannot_be_wrapped_and_run_again() {
    let pool = MockRelayPool::new();
    let pk = pool.mock_public_key();
    let (_server, mut rx) = server(&pool, EncryptionMode::Optional).await;
    let event = request(&Keys::generate(), pk, CTXVM_MESSAGES_KIND, Timestamp::now());

    assert!(delivered(&pool, &mut rx, &event).await);
    assert!(!delivered(&pool, &mut rx, &wrap(&event, pk).await).await);
}

#[tokio::test]
async fn stale_and_future_requests_are_dropped() {
    let pool = MockRelayPool::new();
    let pk = pool.mock_public_key();
    let (_server, mut rx) = server(&pool, EncryptionMode::Required).await;
    let future = Timestamp::from(Timestamp::now().as_secs() + 3_600);

    for created_at in [seconds_ago(3_600), future] {
        let inner = request(&Keys::generate(), pk, CTXVM_MESSAGES_KIND, created_at);
        assert!(!delivered(&pool, &mut rx, &wrap(&inner, pk).await).await);
    }
}

#[tokio::test]
async fn a_request_from_before_the_start_is_dropped() {
    let pool = MockRelayPool::new();
    let pk = pool.mock_public_key();
    let inner = request(&Keys::generate(), pk, CTXVM_MESSAGES_KIND, seconds_ago(60));
    let (_server, mut rx) = server(&pool, EncryptionMode::Required).await;

    assert!(!delivered(&pool, &mut rx, &wrap(&inner, pk).await).await);
}

#[tokio::test]
async fn only_contextvm_messages_are_requests() {
    let pool = MockRelayPool::new();
    let pk = pool.mock_public_key();
    let (_server, mut rx) = server(&pool, EncryptionMode::Required).await;
    let note = request(&Keys::generate(), pk, 1, Timestamp::now());

    assert!(!delivered(&pool, &mut rx, &wrap(&note, pk).await).await);
}
