# Transport Key Authorization Guide (CEP-75)

A ContextVM client signs its traffic with a transport key, which may be
throwaway. CEP-75 lets a user's signer authorize that key to act for them with
one server, with a short-lived kind `27519` event carrying the tags `typ`
(`cep-75`), `aud` (server), `cnf` (transport key) and `exp`. The server verifies it, binds
the transport key to the user, and hands the user's pubkey to the application.
The signer is asked once per session rather than once per message.

```text
client                                   server
  |  tools/call                             |
  |---------------------------------------->|
  |  error -32044 Authorization Required    |
  |<----------------------------------------|
  |     (the user approves in their signer) |
  |  ping + authorization tag               |
  |---------------------------------------->|
  |  result (the key is now bound)          |
  |<----------------------------------------|
  |  tools/call (again, no tag)             |
  |---------------------------------------->|
  |  result                                 |
  |<----------------------------------------|
```

## Server setup

Authorization is opt-in:

```rust
use contextvm_sdk::core::authorization::AuthorizationMode;
use contextvm_sdk::transport::server::{
    NostrServerTransportConfig, TransportAuthorizationConfig,
};

let authorization = TransportAuthorizationConfig::new(AuthorizationMode::Required)
    .with_max_lifetime_secs(3600)
    // Optional: only some requests need an identity (default: all of them).
    .with_requires_authorization(|message| message.method() == Some("tools/call"));

let config = NostrServerTransportConfig::default().with_authorization(authorization);
```

- `Required` answers requests from an unauthorized key with `-32044`;
  `Optional` accepts authorization and never demands it.
- `allowed_public_keys` then lists **user identities**, not transport keys.
- A key on the allowlist that sends no authorization acts for itself. Change
  that rule with `with_direct_identity`.
- The identity arrives as `params._meta.authPubkey`, as
  `IncomingRequest::auth_pubkey`, and in rmcp tools as the `AuthPubkey` request
  extension. A client-supplied `authPubkey` is always stripped.

```rust,ignore
let identity = ctx.extensions.get::<AuthPubkey>().map(|p| p.0.clone());
```

To end a session early (logout, a removed user), take
`authorization_handle()` from the transport or gateway before moving it, and
call `end_binding` or `end_bindings_for_identity`.

Bindings live in memory. After a restart or eviction the client is asked again.

Raw transport applications (without rmcp) must answer `ping`: clients present
their authorization on one. Any answer other than `-32044`, errors included,
confirms it.

## Client setup

Give the client the user's identity signer. It is any `nostr_sdk::NostrSigner`,
so local keys and NIP-46 remote signers both work, and it only ever signs kind
`27519` events. It is separate from the transport key.

```rust,ignore
use contextvm_sdk::transport::client::{
    ClientAuthorizationConfig, NostrClientTransportConfig,
};

let authorization = ClientAuthorizationConfig::new(identity_signer)
    .with_lifetime_secs(3600);

let config = NostrClientTransportConfig::default()
    .with_server_pubkey(server_pubkey)
    .with_authorization(authorization);
```

That is all a client needs: a rejected request is retried once after the user
approves, and the caller sees only the final response.

| Option | Default | Effect |
|--------|---------|--------|
| `identity_pubkey` | the signer's | Identity expected to sign; fixed for the life of the transport |
| `lifetime_secs` | `3600` | Requested lifetime, capped by the server's maximum |
| `proactive` | `false` | Authorize before the first request |
| `with_describe` | names the server and expiry | The text the signer shows the user |
| `with_decline_detection` | matches "rejected", "denied", ... | Tells a refusal from a failure |
| `allow_plaintext` | `false` | Permit sending the authorization unencrypted |

Behaviour worth knowing:

- Concurrent rejections share one signer prompt.
- A binding is renewed in the background on the first request after 80% of its
  lifetime.
- After a refusal the client stops prompting until you call `authorize()`.
  Any other signer failure, or a server that does not accept the
  authorization, pauses prompts for 30 seconds.
- The authorization links the user's identity to the transport key, so it is
  only sent encrypted. With `EncryptionMode::Disabled` nothing is sent unless
  `allow_plaintext` is set.
- One transport key acts for one identity. To switch accounts, create a new
  transport with a new transport key.

To authorize from a user action, or to inspect the state, take a handle before
moving the transport into rmcp:

```rust,ignore
let authorization = transport.authorization_handle().expect("configured");
let client = handler.serve(transport).await?;

authorization.authorize().await?;
assert!(authorization.has_authorization());
```

`NostrMCPProxy::authorization_handle()` does the same for the proxy.

## Things to plan for

- A request waits while the user decides. Give request timeouts enough room for
  that, including the idle timeout of an open stream (CEP-41).
- Fragmented requests (CEP-22) cannot carry the authorization. The client binds
  the key with an ordinary request first. If the server has dropped a binding
  the client still believes in, a fragmented request is dropped silently until
  an ordinary request is rejected and re-authorizes.
- Payments (CEP-8) come after authorization: a priced request is only invoiced
  once the key is authorized.
