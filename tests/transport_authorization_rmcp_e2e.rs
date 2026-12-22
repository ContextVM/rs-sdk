//! CEP-75 with rmcp on both sides: the handshake itself needs authorization, so
//! the internal `ping` reaches the server before `initialize` does.

use std::sync::Arc;
use std::time::Duration;

use contextvm_sdk::core::authorization::AuthorizationMode;
use contextvm_sdk::relay::mock::MockRelayPool;
use contextvm_sdk::transport::client::{
    ClientAuthorizationConfig, NostrClientTransport, NostrClientTransportConfig,
};
use contextvm_sdk::transport::open_stream::{OpenStreamConfig, OpenStreamWriter};
use contextvm_sdk::transport::server::{
    AuthPubkey, NostrServerTransport, NostrServerTransportConfig, TransportAuthorizationConfig,
};
use contextvm_sdk::{call_tool_stream, RelayPoolTrait};
use futures::StreamExt;
use nostr_sdk::prelude::*;
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, ErrorData};
use rmcp::service::RequestContext;
use rmcp::{tool, tool_handler, tool_router, ClientHandler, RoleServer, ServerHandler, ServiceExt};

const WAIT: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct Server;

#[tool_router]
impl Server {
    #[tool(description = "Stream the authorized identity")]
    async fn whoami(&self, ctx: RequestContext<RoleServer>) -> Result<CallToolResult, ErrorData> {
        let identity = ctx
            .extensions
            .get::<AuthPubkey>()
            .map(|p| p.0.clone())
            .unwrap_or_default();
        if let Some(writer) = ctx.extensions.get::<OpenStreamWriter>().cloned() {
            let _ = writer.start().await;
            let _ = writer.write("chunk".to_string()).await;
            let _ = writer.close().await;
        }
        Ok(CallToolResult::success(vec![ContentBlock::text(identity)]))
    }
}

#[tool_handler]
impl ServerHandler for Server {}

#[derive(Clone, Default)]
struct Client;
impl ClientHandler for Client {}

async fn transports(
    authorization: ClientAuthorizationConfig,
) -> (NostrServerTransport, NostrClientTransport) {
    let (client_pool, server_pool) = MockRelayPool::create_pair();
    let server_pubkey = server_pool.mock_public_key().to_hex();
    let server = NostrServerTransport::with_relay_pool(
        NostrServerTransportConfig::default()
            .with_open_stream(OpenStreamConfig::enabled())
            .with_authorization(TransportAuthorizationConfig::new(
                AuthorizationMode::Required,
            )),
        Arc::new(server_pool) as Arc<dyn RelayPoolTrait>,
    )
    .await
    .expect("server transport");
    let client = NostrClientTransport::with_relay_pool(
        NostrClientTransportConfig::default()
            .with_server_pubkey(server_pubkey)
            .with_relay_urls(vec!["wss://mock.relay".to_string()])
            .with_open_stream(OpenStreamConfig::enabled())
            .with_authorization(authorization),
        Arc::new(client_pool),
    )
    .await
    .expect("client transport");
    (server, client)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rmcp_handshake_and_open_stream_behind_authorization() {
    for proactive in [false, true] {
        let identity = Keys::generate();
        let authorization =
            ClientAuthorizationConfig::new(identity.clone()).with_proactive(proactive);
        let (server_transport, client_transport) = transports(authorization).await;
        let stream_handle = client_transport.open_stream_handle();
        let server = tokio::spawn(async move {
            Server
                .serve(server_transport)
                .await
                .expect("serve")
                .waiting()
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;

        let client = tokio::time::timeout(WAIT, Client.serve(client_transport))
            .await
            .expect("handshake timed out")
            .expect("handshake failed");

        let mut call = tokio::time::timeout(
            WAIT,
            call_tool_stream(
                client.peer(),
                &stream_handle,
                CallToolRequestParams::new("whoami"),
            ),
        )
        .await
        .expect("call timed out")
        .expect("call_tool_stream");
        let chunk = tokio::time::timeout(WAIT, call.stream.next())
            .await
            .expect("chunk timed out");
        assert_eq!(chunk.map(|c| c.expect("chunk")), Some("chunk".to_string()));
        let result = tokio::time::timeout(WAIT, &mut call.result)
            .await
            .expect("result timed out")
            .expect("tool result");
        let text = result.content[0].as_text().expect("text").text.clone();
        assert_eq!(text, identity.public_key().to_hex());

        let _ = client.cancel().await;
        server.abort();
    }
}

/// A signer that never answers, as a remote signer nobody is watching.
#[derive(Debug)]
struct SilentSigner(Keys);

impl NostrSigner for SilentSigner {
    fn backend(&self) -> nostr_sdk::signer::SignerBackend<'_> {
        self.0.backend()
    }
    fn get_public_key(&self) -> BoxedFuture<'_, Result<PublicKey, nostr_sdk::signer::SignerError>> {
        Box::pin(std::future::pending())
    }
    fn sign_event(
        &self,
        _unsigned: UnsignedEvent,
    ) -> BoxedFuture<'_, Result<Event, nostr_sdk::signer::SignerError>> {
        Box::pin(std::future::pending())
    }
    fn nip04_encrypt<'a>(
        &'a self,
        public_key: &'a PublicKey,
        content: &'a str,
    ) -> BoxedFuture<'a, Result<String, nostr_sdk::signer::SignerError>> {
        self.0.nip04_encrypt(public_key, content)
    }
    fn nip04_decrypt<'a>(
        &'a self,
        public_key: &'a PublicKey,
        content: &'a str,
    ) -> BoxedFuture<'a, Result<String, nostr_sdk::signer::SignerError>> {
        self.0.nip04_decrypt(public_key, content)
    }
    fn nip44_encrypt<'a>(
        &'a self,
        public_key: &'a PublicKey,
        content: &'a str,
    ) -> BoxedFuture<'a, Result<String, nostr_sdk::signer::SignerError>> {
        self.0.nip44_encrypt(public_key, content)
    }
    fn nip44_decrypt<'a>(
        &'a self,
        public_key: &'a PublicKey,
        payload: &'a str,
    ) -> BoxedFuture<'a, Result<String, nostr_sdk::signer::SignerError>> {
        self.0.nip44_decrypt(public_key, payload)
    }
}

/// The rmcp worker is inside `send` while a proactive prompt is open; cancelling
/// the service must still end it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rmcp_client_shuts_down_while_the_signer_is_pending() {
    let signer: Arc<dyn NostrSigner> = Arc::new(SilentSigner(Keys::generate()));
    let authorization = ClientAuthorizationConfig::new(signer.clone()).with_proactive(true);
    let (_server, client_transport) = transports(authorization).await;
    let handshake =
        tokio::time::timeout(Duration::from_millis(500), Client.serve(client_transport));
    assert!(handshake.await.is_err(), "the signer never answers");

    // Abandoning the handshake stops the worker, which drops the transport.
    let dropped = tokio::time::timeout(WAIT, async {
        while Arc::strong_count(&signer) > 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        dropped.is_ok(),
        "the worker is still waiting for the signer"
    );
}
