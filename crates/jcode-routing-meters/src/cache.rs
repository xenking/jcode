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
    /// Unique per entry, so a build started before an invalidation never
    /// writes into, or clears the mark of, the entry that replaced it.
    id: u64,
    policy: Policy,
    built: Option<(Instant, Snapshot)>,
    building: bool,
}

#[derive(Debug, Default)]
struct Entries {
    next_id: u64,
    list: Vec<Entry>,
}

#[derive(Debug)]
pub struct SnapshotCache {
    ttl: Duration,
    entries: Mutex<Entries>,
}

enum Plan {
    Use(Snapshot),
    Build(u64),
}

impl SnapshotCache {
    pub const fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: Mutex::new(Entries {
                next_id: 0,
                list: Vec::new(),
            }),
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
            Plan::Build(id) => {
                let guard = Building { cache: self, id };
                let snapshot = build();
                guard.with_entry(|entry| entry.built = Some((now, snapshot.clone())));
                snapshot
            }
        }
    }

    fn plan(&self, now: Instant, policy: &Policy) -> Plan {
        let mut entries = self.lock();
        let ttl = self.ttl;
        let fresh = |at: Instant| now.saturating_duration_since(at) < ttl;
        if let Some(entry) = entries
            .list
            .iter_mut()
            .find(|entry| &entry.policy == policy)
        {
            match &entry.built {
                Some((at, snapshot)) if fresh(*at) => return Plan::Use(snapshot.clone()),
                Some((_, snapshot)) if entry.building => return Plan::Use(snapshot.clone()),
                _ => {}
            }
            entry.building = true;
            return Plan::Build(entry.id);
        }
        // Policies change only with the config; drop the ones nobody asks for.
        entries.list.retain(|entry| {
            entry.building || entry.built.as_ref().is_some_and(|(at, _)| fresh(*at))
        });
        let id = entries.next_id;
        entries.next_id += 1;
        entries.list.push(Entry {
            id,
            policy: policy.clone(),
            built: None,
            building: true,
        });
        Plan::Build(id)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn invalidate(&self) {
        self.lock().list.clear();
    }
}

/// Clears the building mark even when `build` panics, so the entry is rebuilt
/// by the next caller instead of serving its old snapshot forever.
struct Building<'a> {
    cache: &'a SnapshotCache,
    id: u64,
}

impl Building<'_> {
    fn with_entry(&self, change: impl FnOnce(&mut Entry)) {
        let mut entries = self.cache.lock();
        if let Some(entry) = entries.list.iter_mut().find(|entry| entry.id == self.id) {
            change(entry);
        }
    }
}

impl Drop for Building<'_> {
    fn drop(&mut self) {
        self.with_entry(|entry| entry.building = false);
    }
}
