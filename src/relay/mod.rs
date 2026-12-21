//! Nostr relay pool management.
//!
//! Wraps nostr-sdk's Client for relay connection, event publishing, and subscription.

#[cfg(any(test, feature = "test-utils"))]
pub mod mock;
#[cfg(any(test, feature = "test-utils"))]
pub use mock::MockRelayPool;

use async_trait::async_trait;

use crate::core::error::{Error, Result};
use nostr_sdk::prelude::*;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::Duration;

const LOG_TARGET: &str = "contextvm_sdk::relay";

/// Configuration for periodic EOSE-based relay liveness probes and automatic reconnection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LivenessConfig {
    /// Interval between consecutive liveness probes.
    pub interval: Duration,
    /// Timeout for each EOSE liveness probe.
    pub timeout: Duration,
}

impl Default for LivenessConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(120),
            timeout: Duration::from_secs(20),
        }
    }
}

/// Trait abstracting relay pool operations, enabling dependency injection and testing.
// async-trait's generated `#[must_use]` future trips clippy::double_must_use on 1.99.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait RelayPoolTrait: Send + Sync {
    /// Connect to the given relay URLs.
    async fn connect(&self, relay_urls: &[String]) -> Result<()>;
    /// Disconnect from all relays.
    async fn disconnect(&self) -> Result<()>;
    /// Publish a pre-built event to relays.
    async fn publish_event(&self, event: &Event) -> Result<EventId>;
    /// Build, sign, and publish an event from a builder.
    async fn publish(&self, builder: EventBuilder) -> Result<EventId>;
    /// Sign an event builder without publishing.
    async fn sign(&self, builder: EventBuilder) -> Result<Event>;
    /// Get the signer associated with this relay pool.
    async fn signer(&self) -> Result<Arc<dyn NostrSigner>>;
    /// Get notifications receiver for event streaming.
    fn notifications(&self) -> tokio::sync::broadcast::Receiver<RelayPoolNotification>;
    /// Get the public key of the signer.
    async fn public_key(&self) -> Result<PublicKey>;
    /// Subscribe to events matching filters.
    async fn subscribe(&self, filters: Vec<Filter>) -> Result<()>;
    /// Sign and publish an event to specific relay URLs.
    async fn publish_to(&self, urls: &[String], builder: EventBuilder) -> Result<EventId>;
    /// Fetch events matching filters from connected relays.
    async fn fetch_events(&self, filters: Vec<Filter>, timeout: Duration) -> Result<Vec<Event>>;
}

/// Relay pool wrapper for managing Nostr relay connections.
pub struct RelayPool {
    client: Arc<Client>,
    liveness_config: LivenessConfig,
    relay_urls: Arc<StdRwLock<Vec<String>>>,
    filters: Arc<StdRwLock<Vec<Filter>>>,
    shutdown: Arc<AtomicBool>,
    rebuild_lock: Arc<tokio::sync::Mutex<()>>,
    monitor_handle: StdMutex<Option<tokio::task::JoinHandle<()>>>,
}

impl RelayPool {
    /// Create a new relay pool with the given signer and default liveness configuration.
    pub async fn new<T>(signer: T) -> Result<Self>
    where
        T: IntoNostrSigner,
    {
        Self::with_liveness_config(signer, LivenessConfig::default()).await
    }

    /// Create a new relay pool with the given signer and custom liveness configuration.
    pub async fn with_liveness_config<T>(signer: T, liveness_config: LivenessConfig) -> Result<Self>
    where
        T: IntoNostrSigner,
    {
        let client = Client::builder().signer(signer).build();

        Ok(Self {
            client: Arc::new(client),
            liveness_config,
            relay_urls: Arc::new(StdRwLock::new(Vec::new())),
            filters: Arc::new(StdRwLock::new(Vec::new())),
            shutdown: Arc::new(AtomicBool::new(false)),
            rebuild_lock: Arc::new(tokio::sync::Mutex::new(())),
            monitor_handle: StdMutex::new(None),
        })
    }

    /// Connect to the given relay URLs.
    pub async fn connect(&self, relay_urls: &[String]) -> Result<()> {
        for url in relay_urls {
            self.client
                .add_relay(url)
                .await
                .map_err(|e| Error::Transport(e.to_string()))?;
        }

        let has_relays = {
            let mut saved = self.relay_urls.write().unwrap_or_else(|e| e.into_inner());
            for url in relay_urls {
                if !saved.contains(url) {
                    saved.push(url.clone());
                }
            }
            !saved.is_empty()
        };

        self.client.connect().await;

        if has_relays && !self.shutdown.load(Ordering::SeqCst) {
            self.spawn_liveness_monitor();
        }

        Ok(())
    }

    /// Disconnect from all relays and stop the background liveness monitor.
    pub async fn disconnect(&self) -> Result<()> {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self
            .monitor_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
        self.client.disconnect().await;
        Ok(())
    }

    fn spawn_liveness_monitor(&self) {
        if self.liveness_config.interval.is_zero() {
            return;
        }

        let mut handle_slot = self
            .monitor_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if handle_slot.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }

        let client = Arc::clone(&self.client);
        let cfg = self.liveness_config;
        let relay_urls = Arc::clone(&self.relay_urls);
        let filters = Arc::clone(&self.filters);
        let shutdown = Arc::clone(&self.shutdown);
        let rebuild_lock = Arc::clone(&self.rebuild_lock);

        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(cfg.interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Consume the immediate first tick so the first probe runs after `cfg.interval`.
            ticker.tick().await;

            loop {
                ticker.tick().await;

                if shutdown.load(Ordering::SeqCst) {
                    break;
                }

                let urls = relay_urls.read().unwrap_or_else(|e| e.into_inner()).clone();
                if urls.is_empty() {
                    continue;
                }

                let probe_client = Arc::clone(&client);
                let rebuild_client = Arc::clone(&client);
                let saved_filters = Arc::clone(&filters);
                let rebuild_shutdown = Arc::clone(&shutdown);
                let timeout = cfg.timeout;

                let res = run_liveness_step(
                    &shutdown,
                    &rebuild_lock,
                    || async move {
                        probe_client
                            .fetch_events(Filter::new().limit(0), timeout)
                            .await
                            .map(|_| ())
                            .map_err(|e| Error::Transport(e.to_string()))
                    },
                    || async move {
                        let filters_snapshot = saved_filters
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        rebuild_and_resubscribe(
                            &rebuild_client,
                            &urls,
                            &filters_snapshot,
                            &rebuild_shutdown,
                        )
                        .await
                    },
                )
                .await;

                if let Err(err) = res {
                    tracing::warn!(
                        target: LOG_TARGET,
                        error = %err,
                        "Relay liveness rebuild failed"
                    );
                }
            }
        });

        *handle_slot = Some(handle);
    }

    /// Publish a pre-built event to relays.
    pub async fn publish_event(&self, event: &Event) -> Result<EventId> {
        let output = self
            .client
            .send_event(event)
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;
        Ok(output.val)
    }

    /// Build, sign, and publish an event from a builder.
    pub async fn publish(&self, builder: EventBuilder) -> Result<EventId> {
        let output = self
            .client
            .send_event_builder(builder)
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;
        Ok(output.val)
    }

    /// Sign an event builder without publishing.
    pub async fn sign(&self, builder: EventBuilder) -> Result<Event> {
        self.client
            .sign_event_builder(builder)
            .await
            .map_err(|e| Error::Transport(e.to_string()))
    }

    /// Get the underlying nostr-sdk Client.
    pub fn client(&self) -> &Arc<Client> {
        &self.client
    }

    /// Get notifications receiver for event streaming.
    pub fn notifications(&self) -> tokio::sync::broadcast::Receiver<RelayPoolNotification> {
        self.client.notifications()
    }

    /// Get the public key of the signer.
    pub async fn public_key(&self) -> Result<PublicKey> {
        let signer = self
            .client
            .signer()
            .await
            .map_err(|e| Error::Other(e.to_string()))?;
        signer
            .get_public_key()
            .await
            .map_err(|e| Error::Other(e.to_string()))
    }

    /// Subscribe to events matching filters.
    pub async fn subscribe(&self, filters: Vec<Filter>) -> Result<()> {
        let saved_filters = filters.clone();
        for filter in filters {
            self.client
                .subscribe(filter, None)
                .await
                .map_err(|e| Error::Transport(e.to_string()))?;
        }
        self.filters
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .extend(saved_filters);
        Ok(())
    }

    /// Sign and publish an event to specific relay URLs.
    pub async fn publish_to(&self, urls: &[String], builder: EventBuilder) -> Result<EventId> {
        let output = self
            .client
            .send_event_builder_to(urls, builder)
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;
        Ok(output.val)
    }

    /// Fetch events matching filters from connected relays.
    pub async fn fetch_events(
        &self,
        filters: Vec<Filter>,
        timeout: Duration,
    ) -> Result<Vec<Event>> {
        let mut all_events = Vec::new();
        for filter in filters {
            let events = self
                .client
                .fetch_events(filter, timeout)
                .await
                .map_err(|e| Error::Transport(e.to_string()))?;
            all_events.extend(events);
        }
        Ok(all_events)
    }
}

#[async_trait]
impl RelayPoolTrait for RelayPool {
    async fn connect(&self, relay_urls: &[String]) -> Result<()> {
        RelayPool::connect(self, relay_urls).await
    }

    async fn disconnect(&self) -> Result<()> {
        RelayPool::disconnect(self).await
    }

    async fn publish_event(&self, event: &Event) -> Result<EventId> {
        RelayPool::publish_event(self, event).await
    }

    async fn publish(&self, builder: EventBuilder) -> Result<EventId> {
        RelayPool::publish(self, builder).await
    }

    async fn sign(&self, builder: EventBuilder) -> Result<Event> {
        RelayPool::sign(self, builder).await
    }

    async fn signer(&self) -> Result<Arc<dyn NostrSigner>> {
        self.client
            .signer()
            .await
            .map_err(|e| Error::Other(e.to_string()))
    }

    fn notifications(&self) -> tokio::sync::broadcast::Receiver<RelayPoolNotification> {
        RelayPool::notifications(self)
    }

    async fn public_key(&self) -> Result<PublicKey> {
        RelayPool::public_key(self).await
    }

    async fn subscribe(&self, filters: Vec<Filter>) -> Result<()> {
        RelayPool::subscribe(self, filters).await
    }

    async fn publish_to(&self, urls: &[String], builder: EventBuilder) -> Result<EventId> {
        RelayPool::publish_to(self, urls, builder).await
    }

    async fn fetch_events(&self, filters: Vec<Filter>, timeout: Duration) -> Result<Vec<Event>> {
        RelayPool::fetch_events(self, filters, timeout).await
    }
}

impl Drop for RelayPool {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self
            .monitor_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
        }
    }
}

/// Execute a single liveness probe step and invoke `rebuild` if the probe fails.
///
/// Re-checks `shutdown` before probing, after probing, and after acquiring
/// `rebuild_lock` so a concurrent shutdown never leaks sockets or triggers a
/// rebuild. Returns `Ok(true)` when a rebuild ran, or `Ok(false)` when healthy
/// or suppressed by shutdown.
async fn run_liveness_step<P, PFut, R, RFut>(
    shutdown: &AtomicBool,
    rebuild_lock: &tokio::sync::Mutex<()>,
    probe: P,
    rebuild: R,
) -> Result<bool>
where
    P: FnOnce() -> PFut,
    PFut: Future<Output = Result<()>>,
    R: FnOnce() -> RFut,
    RFut: Future<Output = Result<()>>,
{
    if shutdown.load(Ordering::SeqCst) {
        return Ok(false);
    }

    if let Err(err) = probe().await {
        if shutdown.load(Ordering::SeqCst) {
            return Ok(false);
        }

        let _guard = rebuild_lock.lock().await;

        if shutdown.load(Ordering::SeqCst) {
            return Ok(false);
        }

        tracing::warn!(
            target: LOG_TARGET,
            error = %err,
            "Relay liveness probe failed; rebuilding relay connections"
        );
        rebuild().await?;
        return Ok(true);
    }

    Ok(false)
}

/// Rebuild relay connections on the existing `Client` and replay saved filters.
///
/// Uses `force_remove_all_relays` + `unsubscribe_all` rather than bare
/// `disconnect` so that:
/// 1. `add_relay` creates fresh `Relay` instances (avoiding a `Relay::disconnect`
///    vs `Relay::connect` `is_running()` race in `nostr-sdk` 0.44).
/// 2. Pool-level `inherit_subscriptions` is cleared before replaying filters so
///    repeated rebuilds do not accumulate duplicate subscriptions.
/// 3. The `Client` and its `notification_sender` broadcast channel remain intact,
///    keeping existing `notifications()` receivers attached.
async fn rebuild_and_resubscribe(
    client: &Client,
    relay_urls: &[String],
    filters: &[Filter],
    shutdown: &AtomicBool,
) -> Result<()> {
    if relay_urls.is_empty() || shutdown.load(Ordering::SeqCst) {
        return Ok(());
    }

    client.force_remove_all_relays().await;
    client.unsubscribe_all().await;

    if shutdown.load(Ordering::SeqCst) {
        return Ok(());
    }

    for url in relay_urls {
        if shutdown.load(Ordering::SeqCst) {
            return Ok(());
        }
        client
            .add_relay(url)
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;
    }

    if shutdown.load(Ordering::SeqCst) {
        return Ok(());
    }

    client.connect().await;

    if shutdown.load(Ordering::SeqCst) {
        return Ok(());
    }

    for filter in filters {
        if shutdown.load(Ordering::SeqCst) {
            return Ok(());
        }
        client
            .subscribe(filter.clone(), None)
            .await
            .map_err(|e| Error::Transport(e.to_string()))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn liveness_config_defaults_match_spec() {
        let cfg = LivenessConfig::default();
        assert_eq!(cfg.interval, Duration::from_secs(120));
        assert_eq!(cfg.timeout, Duration::from_secs(20));
    }

    #[tokio::test]
    async fn healthy_probe_triggers_zero_rebuilds() {
        let shutdown = AtomicBool::new(false);
        let rebuild_lock = tokio::sync::Mutex::new(());
        let rebuild_count = Arc::new(AtomicUsize::new(0));
        let rebuild_count_clone = Arc::clone(&rebuild_count);

        let rebuilt = run_liveness_step(
            &shutdown,
            &rebuild_lock,
            || async { Ok(()) },
            || async move {
                rebuild_count_clone.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .expect("healthy step must succeed");

        assert!(!rebuilt);
        assert_eq!(rebuild_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn failed_probe_triggers_exactly_one_rebuild() {
        let shutdown = AtomicBool::new(false);
        let rebuild_lock = tokio::sync::Mutex::new(());
        let rebuild_count = Arc::new(AtomicUsize::new(0));
        let rebuild_count_clone = Arc::clone(&rebuild_count);

        let rebuilt = run_liveness_step(
            &shutdown,
            &rebuild_lock,
            || async { Err(Error::Transport("probe timed out".into())) },
            || async move {
                rebuild_count_clone.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .expect("failed probe with healthy rebuild must return Ok(true)");

        assert!(rebuilt);
        assert_eq!(rebuild_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn shutdown_before_probe_suppresses_probe_and_rebuild() {
        let shutdown = AtomicBool::new(true);
        let rebuild_lock = tokio::sync::Mutex::new(());
        let probe_count = Arc::new(AtomicUsize::new(0));
        let rebuild_count = Arc::new(AtomicUsize::new(0));
        let probe_count_clone = Arc::clone(&probe_count);
        let rebuild_count_clone = Arc::clone(&rebuild_count);

        let rebuilt = run_liveness_step(
            &shutdown,
            &rebuild_lock,
            || async move {
                probe_count_clone.fetch_add(1, Ordering::SeqCst);
                Err(Error::Transport("should not run".into()))
            },
            || async move {
                rebuild_count_clone.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .expect("shutdown step must return Ok(false)");

        assert!(!rebuilt);
        assert_eq!(probe_count.load(Ordering::SeqCst), 0);
        assert_eq!(rebuild_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn shutdown_during_failed_probe_suppresses_rebuild() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let rebuild_lock = tokio::sync::Mutex::new(());
        let rebuild_count = Arc::new(AtomicUsize::new(0));
        let shutdown_in_probe = Arc::clone(&shutdown);
        let rebuild_count_clone = Arc::clone(&rebuild_count);

        let rebuilt = run_liveness_step(
            &shutdown,
            &rebuild_lock,
            || async move {
                // Simulate disconnect() occurring while the probe is in flight.
                shutdown_in_probe.store(true, Ordering::SeqCst);
                Err(Error::Transport("probe failed during shutdown".into()))
            },
            || async move {
                rebuild_count_clone.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .expect("shutdown during probe must suppress rebuild cleanly");

        assert!(!rebuilt);
        assert_eq!(rebuild_count.load(Ordering::SeqCst), 0);
    }
}
