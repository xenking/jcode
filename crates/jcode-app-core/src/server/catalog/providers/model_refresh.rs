//! Refresh live catalogs even when a session stays attached for days.

use crate::bus::Bus;
use crate::provider::Provider;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

const REFRESH_INTERVAL: Duration = Duration::from_secs(30 * 60);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(2 * 60);

// One loop per provider kind, not per instance. Every session forks its own
// provider, so a per-instance loop multiplied forced refreshes by the number
// of live forks, which fired in step after reconnect bursts. Catalogs live in
// process-wide services, and request-time staleness checks cover other
// account scopes. The loop refreshes through any live fork of its kind, so it
// survives the session that started it.
// ponytail: one loop per kind; key by account scope if per-account staleness shows up.
type Forks = HashMap<String, Vec<Weak<dyn Provider>>>;

static WATCHED: LazyLock<Mutex<Forks>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn watched() -> std::sync::MutexGuard<'static, Forks> {
    WATCHED.lock().unwrap_or_else(|error| error.into_inner())
}

pub(super) fn ensure_periodic_refresh(provider: &Arc<dyn Provider>) -> bool {
    let key = provider.name().to_owned();
    let weak = Arc::downgrade(provider);
    {
        let mut watched = watched();
        // An entry exists exactly while its loop runs.
        if let Some(forks) = watched.get_mut(&key) {
            forks.retain(|fork| fork.strong_count() > 0);
            if !forks.iter().any(|fork| Weak::ptr_eq(fork, &weak)) {
                forks.push(weak);
            }
            return false;
        }
        watched.insert(key.clone(), vec![weak]);
    }
    tokio::spawn(refresh_periodically(key));
    true
}

/// A live fork of `key`, or none, in which case the loop's entry is removed
/// under the same lock so the next attach starts a new loop.
fn live_fork(key: &str) -> Option<Arc<dyn Provider>> {
    let mut watched = watched();
    let forks = watched.get_mut(key)?;
    forks.retain(|fork| fork.strong_count() > 0);
    let live = forks.iter().find_map(Weak::upgrade);
    if live.is_none() {
        watched.remove(key);
    }
    live
}

async fn refresh_periodically(key: String) {
    // Attach-time prefetch handles the initial load. Do not immediately issue
    // another full fanout or turn missed ticks after suspend into a request burst.
    let mut ticks = tokio::time::interval_at(
        tokio::time::Instant::now() + REFRESH_INTERVAL,
        REFRESH_INTERVAL,
    );
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        let Some(provider) = live_fork(&key) else {
            break;
        };
        let result = tokio::time::timeout(REFRESH_TIMEOUT, provider.refresh_model_catalog()).await;
        match result {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => crate::logging::debug(&format!(
                "Periodic {} model catalog refresh failed: {error}",
                provider.name()
            )),
            Err(_) => crate::logging::debug(&format!(
                "Periodic {} model catalog refresh timed out",
                provider.name()
            )),
        }
        // Fanout may have refreshed some endpoints before another failed or
        // timed out. Publish partial discoveries as well as complete success.
        Bus::global().publish_models_updated();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Probe {
        name: &'static str,
        calls: AtomicUsize,
        hangs: bool,
    }

    fn probe(name: &'static str, hangs: bool) -> Arc<Probe> {
        Arc::new(Probe {
            name,
            calls: AtomicUsize::new(0),
            hangs,
        })
    }

    #[async_trait::async_trait]
    impl Provider for Probe {
        async fn complete(
            &self,
            _: &[crate::message::Message],
            _: &[crate::message::ToolDefinition],
            _: &str,
            _: Option<&str>,
        ) -> anyhow::Result<crate::provider::EventStream> {
            unreachable!("model discovery must not send a chat prompt")
        }
        fn name(&self) -> &str {
            self.name
        }
        fn model(&self) -> String {
            "offline-fallback".into()
        }
        fn fork(&self) -> Arc<dyn Provider> {
            unreachable!()
        }
        async fn prefetch_models(&self) -> anyhow::Result<()> {
            panic!("periodic refresh must bypass fresh prefetch caches")
        }
        async fn refresh_model_catalog(
            &self,
        ) -> anyhow::Result<jcode_provider_core::ModelCatalogRefreshSummary> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.hangs {
                std::future::pending::<()>().await;
            }
            anyhow::bail!("temporary catalog outage")
        }
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_model_refresh_runs_every_half_hour_and_deduplicates_attaches() {
        const KIND: &str = "periodic-discovery-probe";
        let owner = probe(KIND, false);
        let provider: Arc<dyn Provider> = owner.clone();
        assert!(ensure_periodic_refresh(&provider));
        assert!(!ensure_periodic_refresh(&provider));
        // Every session forks its own provider. Forks of one kind share the
        // loop, or a reconnect burst multiplies forced refreshes.
        let fork = probe(KIND, false);
        let fork_provider: Arc<dyn Provider> = fork.clone();
        assert!(!ensure_periodic_refresh(&fork_provider));
        tokio::task::yield_now().await;
        assert_eq!(owner.calls.load(Ordering::SeqCst), 0);
        for expected in 1..=2 {
            tokio::time::advance(REFRESH_INTERVAL).await;
            tokio::task::yield_now().await;
            assert_eq!(owner.calls.load(Ordering::SeqCst), expected);
            assert_eq!(fork.calls.load(Ordering::SeqCst), 0);
        }
        // The session that started the loop closes; the surviving one keeps
        // receiving refreshes, and repeated failures do not kill the timer.
        let weak = Arc::downgrade(&provider);
        drop(provider);
        drop(owner);
        assert_eq!(weak.strong_count(), 0);
        tokio::time::advance(REFRESH_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(fork.calls.load(Ordering::SeqCst), 1);
        // With no live session left the loop stops, without keeping a closed
        // provider alive, and the next attach starts a new one.
        drop(fork_provider);
        drop(fork);
        tokio::time::advance(REFRESH_INTERVAL).await;
        tokio::task::yield_now().await;
        let next: Arc<dyn Provider> = probe(KIND, false);
        assert!(ensure_periodic_refresh(&next));
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_model_refresh_recovers_from_a_hung_catalog_request() {
        let probe = probe("hung-discovery-probe", true);
        let provider: Arc<dyn Provider> = probe.clone();
        assert!(ensure_periodic_refresh(&provider));
        tokio::task::yield_now().await;
        tokio::time::advance(REFRESH_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
        tokio::time::advance(REFRESH_TIMEOUT).await;
        tokio::task::yield_now().await;
        tokio::time::advance(REFRESH_INTERVAL).await;
        tokio::task::yield_now().await;
        assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
    }
}
