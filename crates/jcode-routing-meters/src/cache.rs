//! Short-lived memo so a burst of routing decisions shares one snapshot.
//!
//! A build reads the request history from SQLite and can take seconds under
//! I/O load. It runs outside the lock: while one caller rebuilds an expired
//! snapshot, the others get the previous one instead of queueing behind it.
//! Each policy has its own entry, so the routing policies of different
//! providers do not evict each other.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use jcode_routing_policy::{Policy, Snapshot};

#[derive(Debug)]
struct Entry {
    policy: Policy,
    built: Option<(Instant, Snapshot)>,
    building: bool,
}

#[derive(Debug)]
pub struct SnapshotCache {
    ttl: Duration,
    entries: Mutex<Vec<Entry>>,
}

enum Plan {
    Use(Snapshot),
    Build,
}

impl SnapshotCache {
    pub const fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: Mutex::new(Vec::new()),
        }
    }

    /// The cached snapshot for an equal policy while it is younger than the
    /// TTL. Past the TTL the caller rebuilds it with `build`, unless another
    /// caller already is, in which case the expired snapshot is returned.
    pub fn get(&self, policy: &Policy, build: impl FnOnce() -> Snapshot) -> Snapshot {
        self.get_at(Instant::now(), policy, build)
    }

    pub fn get_at(
        &self,
        now: Instant,
        policy: &Policy,
        build: impl FnOnce() -> Snapshot,
    ) -> Snapshot {
        match self.plan(now, policy) {
            Plan::Use(snapshot) => snapshot,
            Plan::Build => {
                let guard = Building {
                    cache: self,
                    policy,
                };
                let snapshot = build();
                guard.finish(now, snapshot.clone());
                snapshot
            }
        }
    }

    fn plan(&self, now: Instant, policy: &Policy) -> Plan {
        let mut entries = self.lock();
        let ttl = self.ttl;
        let fresh = |at: Instant| now.saturating_duration_since(at) < ttl;
        if let Some(entry) = entries.iter_mut().find(|entry| &entry.policy == policy) {
            match &entry.built {
                Some((at, snapshot)) if fresh(*at) => return Plan::Use(snapshot.clone()),
                Some((_, snapshot)) if entry.building => return Plan::Use(snapshot.clone()),
                _ => {}
            }
            entry.building = true;
            return Plan::Build;
        }
        // Policies change only with the config; drop the ones nobody asks for.
        entries.retain(|entry| {
            entry.building || entry.built.as_ref().is_some_and(|(at, _)| fresh(*at))
        });
        entries.push(Entry {
            policy: policy.clone(),
            built: None,
            building: true,
        });
        Plan::Build
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Entry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn invalidate(&self) {
        self.lock().clear();
    }
}

/// Clears the building mark even when `build` panics, so the entry is rebuilt
/// by the next caller instead of serving its old snapshot forever.
struct Building<'a> {
    cache: &'a SnapshotCache,
    policy: &'a Policy,
}

impl Building<'_> {
    fn finish(self, at: Instant, snapshot: Snapshot) {
        if let Some((mut entries, index)) = self.entry() {
            entries[index].built = Some((at, snapshot));
        }
    }

    fn entry(&self) -> Option<(std::sync::MutexGuard<'_, Vec<Entry>>, usize)> {
        let entries = self.cache.lock();
        let index = entries
            .iter()
            .position(|entry| &entry.policy == self.policy)?;
        Some((entries, index))
    }
}

impl Drop for Building<'_> {
    fn drop(&mut self) {
        if let Some((mut entries, index)) = self.entry() {
            entries[index].building = false;
        }
    }
}
