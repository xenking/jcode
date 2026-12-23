//! History the engine cannot derive from one snapshot: consecutive-failure
//! counts per account. Persisted under the jcode home so a daemon reload does
//! not forget a recent eviction.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use jcode_routing_policy::{AccountId, Availability, HealthTracker};
use serde::{Deserialize, Serialize};

/// Unchanged state is flushed at most this often. Failures flush at once.
const SAVE_INTERVAL_SECS: i64 = 30;

const FILE: &str = "routing-health.json";

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Learned {
    health: BTreeMap<String, HealthTracker>,
    quota_windows: BTreeMap<String, String>,
    /// Unix seconds of each account's latest failure.
    failed_at: BTreeMap<String, i64>,
    #[serde(skip)]
    saved_at: i64,
    #[serde(skip)]
    dirty: bool,
}

impl Learned {
    pub(super) fn load(home: Option<&Path>) -> Self {
        home.map(|home| home.join(FILE))
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub(super) fn availability(&self, account: &AccountId, now: i64) -> Availability {
        self.health
            .get(account.as_str())
            .map_or(Availability::Ready, |tracker| tracker.availability(now))
    }

    pub(super) fn on_success(&mut self, account: &AccountId) {
        if let Some(tracker) = self.health.get_mut(account.as_str()) {
            tracker.on_success();
            self.dirty = true;
        }
    }

    pub(super) fn on_failure(
        &mut self,
        account: &AccountId,
        now: i64,
        evict_after: u32,
        evict_for_secs: u64,
        quota_window: Option<&str>,
    ) -> Availability {
        self.dirty = true;
        self.saved_at = 0;
        let availability = self
            .health
            .entry(account.to_string())
            .or_default()
            .on_failure(now, evict_after, evict_for_secs);
        self.failed_at.insert(account.to_string(), now);
        if let Some(window) = quota_window {
            self.quota_windows
                .insert(account.to_string(), window.to_owned());
        } else {
            self.quota_windows.remove(account.as_str());
        }
        availability
    }

    pub(super) fn evicted_quota_window(&self, account: &AccountId, now: i64) -> Option<&str> {
        self.evicted_until(account, now)?;
        self.quota_windows.get(account.as_str()).map(String::as_str)
    }

    /// Forgets every eviction and failure streak.
    pub(super) fn clear_health(&mut self) {
        self.health.clear();
        self.quota_windows.clear();
        self.failed_at.clear();
        self.dirty = true;
        self.saved_at = 0;
    }

    /// Forgets the eviction and failure streak of every account that signed
    /// in again at or after its latest failure. A failure from before that
    /// time was recorded is kept, since it cannot be ordered. True when any
    /// account was forgiven.
    pub(super) fn forget_renewed(
        &mut self,
        logged_in_at: impl Fn(&AccountId) -> Option<i64>,
    ) -> bool {
        let renewed: Vec<String> = self
            .failed_at
            .iter()
            .filter(|(id, failed)| {
                AccountId::parse(id)
                    .and_then(|account| logged_in_at(&account))
                    .is_some_and(|login| login >= **failed)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &renewed {
            self.health.remove(id);
            self.quota_windows.remove(id);
            self.failed_at.remove(id);
        }
        if !renewed.is_empty() {
            self.dirty = true;
            self.saved_at = 0;
        }
        !renewed.is_empty()
    }

    pub(super) fn evicted_until(&self, account: &AccountId, now: i64) -> Option<i64> {
        match self.availability(account, now) {
            Availability::Evicted { until } => Some(until),
            _ => None,
        }
    }

    /// Serialized state when it changed and is due, so the caller writes the
    /// file without holding the lock.
    pub(super) fn take_save(
        &mut self,
        home: Option<&Path>,
        now: i64,
    ) -> Option<(PathBuf, Vec<u8>)> {
        if !self.dirty || now - self.saved_at < SAVE_INTERVAL_SECS {
            return None;
        }
        let path = home?.join(FILE);
        let bytes = serde_json::to_vec(self).ok()?;
        self.dirty = false;
        self.saved_at = now;
        Some((path, bytes))
    }
}

pub(super) fn write(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return;
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, bytes).is_ok() && std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}
