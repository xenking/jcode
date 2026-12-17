//! Short-lived memo so a burst of routing decisions shares one snapshot.
//!
//! A build reads the request history from SQLite and can take seconds under
//! I/O load. It runs outside the lock: while one caller rebuilds an expired
//! snapshot, the others get the previous one instead of queueing behind it.
//! Each policy has its own entry, so the routing policies of different
//! providers do not evict each other.
//!
//! Every build gets a token from one counter. A snapshot is published only
//! when its build started after the latest invalidation and after the build
//! of the snapshot it replaces, so a slow build never overwrites newer data.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use jcode_routing_policy::{Policy, Snapshot};

#[derive(Debug)]
struct Built {
    at: Instant,
    token: u64,
    snapshot: Snapshot,
}

#[derive(Debug)]
struct Entry {
    policy: Policy,
    built: Option<Built>,
    /// Tokens of the builds in flight for this policy.
    building: Vec<u64>,
    /// Builds with a smaller token started before the last invalidation.
    floor: u64,
}

impl Entry {
    fn current(&self, now: Instant, ttl: Duration) -> Option<&Built> {
        self.built.as_ref().filter(|built| {
            built.token >= self.floor && now.saturating_duration_since(built.at) < ttl
        })
    }
}

#[derive(Debug)]
struct Entries {
    next_token: u64,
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
                next_token: 0,
                list: Vec::new(),
            }),
        }
    }

    /// The cached snapshot for an equal policy while it is younger than the
    /// TTL and no invalidation came after its build. Otherwise the caller
    /// builds one with `build`, unless a build that started after the last
    /// invalidation is already running, in which case the previous snapshot
    /// is returned.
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
            Plan::Build(token) => {
                let guard = Building {
                    cache: self,
                    policy,
                    token,
                };
                let snapshot = build();
                guard.publish(now, snapshot.clone());
                snapshot
            }
        }
    }

    fn plan(&self, now: Instant, policy: &Policy) -> Plan {
        let ttl = self.ttl;
        let mut entries = self.lock();
        let token = entries.next_token;
        let index = match entries
            .list
            .iter()
            .position(|entry| &entry.policy == policy)
        {
            Some(index) => index,
            None => {
                // Policies change only with the config; drop the ones nobody asks for.
                entries.list.retain(|entry| {
                    !entry.building.is_empty() || entry.current(now, ttl).is_some()
                });
                entries.list.push(Entry {
                    policy: policy.clone(),
                    built: None,
                    building: Vec::new(),
                    floor: 0,
                });
                entries.list.len() - 1
            }
        };
        let entry = &mut entries.list[index];
        if let Some(built) = entry.current(now, ttl) {
            return Plan::Use(built.snapshot.clone());
        }
        let floor = entry.floor;
        if let Some(built) = &entry.built
            && entry.building.iter().any(|started| *started >= floor)
        {
            return Plan::Use(built.snapshot.clone());
        }
        entry.building.push(token);
        entries.next_token += 1;
        Plan::Build(token)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Forget every snapshot: the next caller of each policy builds a new one.
    pub fn invalidate(&self) {
        let mut entries = self.lock();
        let floor = entries.next_token;
        for entry in &mut entries.list {
            entry.floor = floor;
        }
    }
}

/// One build in flight. Dropping it, even when `build` panics, removes it from
/// its entry, so a later caller builds instead of waiting on it forever.
struct Building<'a> {
    cache: &'a SnapshotCache,
    policy: &'a Policy,
    token: u64,
}

impl Building<'_> {
    fn with_entry(&self, change: impl FnOnce(&mut Entry)) {
        let mut entries = self.cache.lock();
        if let Some(entry) = entries
            .list
            .iter_mut()
            .find(|entry| &entry.policy == self.policy)
        {
            change(entry);
        }
    }

    fn publish(&self, at: Instant, snapshot: Snapshot) {
        let token = self.token;
        self.with_entry(|entry| {
            let newer = entry.built.as_ref().is_none_or(|built| built.token < token);
            if token >= entry.floor && newer {
                entry.built = Some(Built {
                    at,
                    token,
                    snapshot,
                });
            }
        });
    }
}

impl Drop for Building<'_> {
    fn drop(&mut self) {
        let token = self.token;
        self.with_entry(|entry| entry.building.retain(|started| *started != token));
    }
}
