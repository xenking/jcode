//! The server's single publication authority for live session runtimes.
//!
//! Callers can inspect the registry, but cannot mutate its map. A reservation
//! spans lookup, construction/restoration, and publication for one session ID.
//! Every creation path uses the same gate, including headed and headless work.

use crate::agent::{Agent, MobileReceipts, TurnObserver};
use crate::provider::Provider;

#[derive(Debug)]
pub(super) struct SessionOwned(String);

impl std::fmt::Display for SessionOwned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Session {} still has a runtime owner", self.0)
    }
}

impl std::error::Error for SessionOwned {}

/// Server-owned handles for lazy restoration, scoped to the publication authority.
pub(super) struct WorkerReviveContext {
    pub provider: Arc<dyn crate::provider::Provider>,
    pub members: Arc<RwLock<HashMap<String, super::SwarmMember>>>,
    pub mcp_pool: Arc<tokio::sync::OnceCell<Arc<crate::mcp::SharedMcpPool>>>,
    pub shutdown_signals: Arc<RwLock<HashMap<String, jcode_agent_runtime::InterruptSignal>>>,
    pub soft_interrupt_queues: super::SessionInterruptQueues,
}
use anyhow::{Result, bail};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, OnceLock, Weak};
use tokio::sync::{Mutex, OwnedMutexGuard, RwLock, RwLockReadGuard, mpsc};

type AgentHandle = Arc<Mutex<Agent>>;
type AgentMap = HashMap<String, AgentHandle>;

/// Capture out-of-band observations from the published owner, not a
/// connection's provisional provider. This also covers headless sessions.
struct SessionObservers {
    turn: TurnObserver,
    provider: Weak<dyn Provider>,
    receipts: MobileReceipts,
}

impl SessionObservers {
    fn new(agent: &Agent) -> Self {
        Self {
            turn: agent.server_turn_observer(),
            provider: Arc::downgrade(&agent.provider_handle()),
            receipts: agent.mobile_receipts(),
        }
    }
}

static SESSION_PROVIDERS: LazyLock<StdMutex<HashMap<String, Weak<dyn Provider>>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

pub(super) fn register_session_provider(session_id: &str, provider: &Arc<dyn Provider>) {
    if let Ok(mut map) = SESSION_PROVIDERS.lock() {
        map.retain(|_, provider| provider.strong_count() > 0);
        map.insert(session_id.to_owned(), Arc::downgrade(provider));
    }
}

pub(crate) fn replace_session_provider_if_current(
    session_id: &str,
    previous: &Arc<dyn Provider>,
    replacement: &Arc<dyn Provider>,
) {
    if let Ok(mut map) = SESSION_PROVIDERS.lock()
        && let Some(live) = map.get_mut(session_id)
        && live.ptr_eq(&Arc::downgrade(previous))
    {
        *live = Arc::downgrade(replacement);
    }
}

pub(super) fn rename_session_provider(old_id: &str, new_id: &str) {
    if let Ok(mut map) = SESSION_PROVIDERS.lock()
        && let Some(provider) = map.remove(old_id)
    {
        map.insert(new_id.to_owned(), provider);
    }
}

pub(super) fn remove_session_provider(session_id: &str) {
    if let Ok(mut map) = SESSION_PROVIDERS.lock() {
        map.remove(session_id);
    }
}

pub(super) fn provider_for_session(session_id: &str) -> Option<Arc<dyn Provider>> {
    SESSION_PROVIDERS
        .lock()
        .unwrap_or_else(|poisoned| {
            crate::logging::warn("Recovering poisoned session provider registry");
            poisoned.into_inner()
        })
        .get(session_id)?
        .upgrade()
}
#[path = "../../last_turn_failure.rs"]
mod last_turn_failure;
pub(super) use last_turn_failure::FailureCategory;

#[derive(Default)]
pub(crate) struct SessionManager {
    agents: RwLock<AgentMap>,
    pub(super) mobile_views: super::mobile_local::Views,
    headless_sink: StdMutex<Option<mpsc::WeakUnboundedSender<crate::protocol::ServerEvent>>>,
    reservations: StdMutex<HashMap<String, Weak<Mutex<()>>>>,
    owners: StdMutex<HashMap<String, Weak<Mutex<Agent>>>>,
    observers: StdMutex<HashMap<String, SessionObservers>>,
    unloaded: StdMutex<HashSet<String>>,
    idle_eviction_count: AtomicU64,
    revive: OnceLock<WorkerReviveContext>,
    #[cfg(all(test, target_os = "linux"))]
    pub(super) before_relay_lock: OnceLock<tokio::sync::Notify>,
    // Idle EOF removes both the Agent and the swarm member. Keep diagnostics
    // separate from their lifetimes, never from the lifetime of this daemon.
    turn_failures: StdMutex<HashMap<String, last_turn_failure::Record>>,
}

#[cfg(test)]
#[path = "session_manager_tests.rs"]
mod tests;

/// F2 can start a fresh daemon before the old one finishes its EOF cleanup.
pub(crate) fn another_daemon_owns_session(session_id: &str) -> bool {
    let Some(dir) = crate::storage::active_pids_dir() else {
        return false;
    };
    let marker = match std::fs::read_to_string(dir.join(session_id)) {
        Ok(marker) => marker,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(error) => {
            crate::logging::warn(&format!(
                "Could not read active PID for {session_id}: {error}"
            ));
            return false;
        }
    };
    match marker.trim().parse::<u32>() {
        Ok(pid) => pid != std::process::id(),
        Err(error) => {
            crate::logging::warn(&format!("Invalid active PID for {session_id}: {error}"));
            false
        }
    }
}

/// Remove a live server session and its process-presence marker as one
/// lifecycle operation. Server-owned sessions all share the long-running
/// server PID, so leaving the marker behind makes presence UIs count the
/// removed session forever.
pub(crate) async fn remove_session_entry(
    sessions: &super::SessionAgents,
    session_id: &str,
) -> Option<AgentHandle> {
    let removed = sessions.remove(session_id).await;
    sessions.forget_idle_unloaded(session_id);
    if removed.is_some() {
        if !another_daemon_owns_session(session_id) {
            crate::storage::unregister_active_pid(session_id);
        }
        crate::session_env::remove_session_env(session_id);
    }
    removed
}

impl SessionManager {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// A live headless member needs an open sender for reachability checks,
    /// but has no UI to receive its events. Share just this discard queue, not
    /// a client sender, attachment, callback, interrupt or session identity.
    /// The last member dropping its sender lets the drain task exit.
    pub(super) fn headless_event_sink(
        &self,
    ) -> mpsc::UnboundedSender<crate::protocol::ServerEvent> {
        let mut sink = self
            .headless_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(tx) = sink.as_ref().and_then(mpsc::WeakUnboundedSender::upgrade)
            && !tx.is_closed()
        {
            return tx;
        }
        let (tx, mut rx) = mpsc::unbounded_channel();
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        *sink = Some(tx.downgrade());
        tx
    }

    pub(super) fn turn_observer(&self, session_id: &str) -> Option<crate::agent::TurnObserver> {
        self.observers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .map(|observer| observer.turn.clone())
    }

    pub(super) fn mobile_observer(
        &self,
        session_id: &str,
    ) -> Option<(Arc<dyn Provider>, MobileReceipts)> {
        let observers = self
            .observers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let observer = observers.get(session_id)?;
        // A turn can temporarily serve a different provider while its agent
        // stays locked. Follow the same swaps as history and session control.
        let provider = provider_for_session(session_id).or_else(|| observer.provider.upgrade())?;
        Some((provider, observer.receipts.clone()))
    }

    pub(super) async fn get(&self, session_id: &str) -> Option<AgentHandle> {
        self.agents.read().await.get(session_id).cloned()
    }

    pub(super) async fn contains(&self, session_id: &str) -> bool {
        self.agents.read().await.contains_key(session_id)
    }

    pub(super) async fn ids(&self) -> HashSet<String> {
        self.agents.read().await.keys().cloned().collect()
    }

    pub(super) async fn handles(&self) -> Vec<AgentHandle> {
        self.agents.read().await.values().cloned().collect()
    }

    /// A point-in-time copy of the live runtimes. Holding it does not block
    /// publication or removal.
    pub(super) async fn snapshot(&self) -> AgentMap {
        self.agents.read().await.clone()
    }

    /// Like [`Self::snapshot`] but gives up instead of waiting behind a writer.
    pub(super) fn try_snapshot(&self) -> Option<AgentMap> {
        self.agents.try_read().ok().map(|agents| agents.clone())
    }

    /// Freeze the session index: no runtime can be published or removed while
    /// the returned fence is alive. Gives up instead of waiting behind a writer.
    pub(super) fn try_freeze(&self) -> Option<SessionIndexFence<'_>> {
        self.agents.try_read().ok().map(SessionIndexFence)
    }

    /// Publish the context idle workers are revived with. The first call wins.
    pub(super) fn install_revive(&self, init: impl FnOnce() -> WorkerReviveContext) {
        self.revive.get_or_init(init);
    }

    pub(super) fn revive_context(&self) -> Option<&WorkerReviveContext> {
        self.revive.get()
    }

    /// Acquire before any connection, registry or agent guard. Cancellation
    /// drops the owned guard, so an abandoned restore cannot strand a slot.
    pub(super) async fn reserve(&self, session_id: &str) -> SessionReservation<'_> {
        SessionReservation {
            manager: self,
            session_id: session_id.to_owned(),
            _guard: self.reservation_gate(session_id).lock_owned().await,
        }
    }

    pub(super) fn try_reserve(&self, session_id: &str) -> Option<SessionReservation<'_>> {
        let Ok(guard) = self.reservation_gate(session_id).try_lock_owned() else {
            return None;
        };
        Some(SessionReservation {
            manager: self,
            session_id: session_id.to_owned(),
            _guard: guard,
        })
    }

    fn reservation_gate(&self, session_id: &str) -> Arc<Mutex<()>> {
        let mut gates = self
            .reservations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        gates.retain(|_, gate| gate.strong_count() > 0);
        match gates.get(session_id).and_then(Weak::upgrade) {
            Some(gate) => gate,
            None => {
                let gate = Arc::new(Mutex::new(()));
                gates.insert(session_id.to_owned(), Arc::downgrade(&gate));
                gate
            }
        }
    }

    pub(super) fn is_idle_unloaded(&self, session_id: &str) -> bool {
        self.unloaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(session_id)
    }

    pub(super) fn forget_idle_unloaded(&self, session_id: &str) {
        self.unloaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(session_id);
    }

    pub(super) fn idle_eviction_count(&self) -> u64 {
        self.idle_eviction_count.load(Ordering::Relaxed)
    }

    pub(super) async fn register_new(&self, session_id: String, agent: AgentHandle) -> Result<()> {
        self.reserve(&session_id).await.publish(agent).await
    }

    pub(super) async fn get_or_start<F, Fut>(
        &self,
        session_id: &str,
        start: F,
    ) -> Result<AgentHandle>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<AgentHandle>>,
    {
        let slot = self.reserve(session_id).await;
        if let Some(agent) = slot.existing().await {
            return Ok(agent);
        }
        slot.ensure_vacant()?;
        let agent = start().await?;
        slot.publish(Arc::clone(&agent)).await?;
        Ok(agent)
    }

    pub(super) async fn remove(&self, session_id: &str) -> Option<AgentHandle> {
        let mut agents = self.agents.write().await;
        let removed = agents.remove(session_id);
        if removed.is_some() {
            self.observers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(session_id);
        }
        removed
    }

    pub(super) async fn remove_if_same(&self, session_id: &str, expected: &AgentHandle) -> bool {
        let mut agents = self.agents.write().await;
        if agents
            .get(session_id)
            .is_some_and(|agent| Arc::ptr_eq(agent, expected))
        {
            agents.remove(session_id);
            self.observers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(session_id);
            true
        } else {
            false
        }
    }

    pub(super) async fn retain(&self, mut keep: impl FnMut(&String, &AgentHandle) -> bool) {
        let mut agents = self.agents.write().await;
        agents.retain(|id, agent| keep(id, agent));
        self.observers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|id, _| agents.contains_key(id));
    }

    #[cfg(test)]
    pub(super) fn from_agents(agents: AgentMap) -> Self {
        let observers = agents
            .iter()
            .filter_map(|(id, agent)| {
                agent
                    .try_lock()
                    .ok()
                    .map(|owner| (id.clone(), SessionObservers::new(&owner)))
            })
            .collect();
        let owners = agents
            .iter()
            .map(|(id, agent)| (id.clone(), Arc::downgrade(agent)))
            .collect();
        Self {
            agents: RwLock::new(agents),
            mobile_views: Default::default(),
            headless_sink: StdMutex::default(),
            reservations: StdMutex::default(),
            owners: StdMutex::new(owners),
            observers: StdMutex::new(observers),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(super) async fn clear_for_test(&self) {
        self.agents.write().await.clear();
        self.owners.lock().unwrap().clear();
        self.observers.lock().unwrap().clear();
        self.turn_failures.lock().unwrap().clear();
    }

    #[cfg(test)]
    pub(super) async fn write_for_test(&self) -> tokio::sync::RwLockWriteGuard<'_, AgentMap> {
        self.agents.write().await
    }
}

/// A read fence over the live-runtime index. See [`SessionManager::try_freeze`].
pub(super) struct SessionIndexFence<'a>(RwLockReadGuard<'a, AgentMap>);

impl SessionIndexFence<'_> {
    pub(super) fn get(&self, session_id: &str) -> Option<&AgentHandle> {
        self.0.get(session_id)
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&String, &AgentHandle)> {
        self.0.iter()
    }
}

/// Only the manager can construct a publication capability. There is no raw
/// write-map accessor in production, and publication never replaces an owner.
pub(super) struct SessionReservation<'a> {
    manager: &'a SessionManager,
    session_id: String,
    _guard: OwnedMutexGuard<()>,
}

impl SessionReservation<'_> {
    /// No refresh or live attach. Keep both the slot and the OS turn lock
    /// until this daemon has exclusively registered the verified snapshot.
    pub(super) async fn restore_relay(
        &self,
        mut owner: Agent,
        working_dir: Option<&str>,
        expected: [u8; 32],
        selfdev: bool,
    ) -> Result<(
        AgentHandle,
        crate::session::SessionStatus,
        bool,
        crate::agent::RuntimeMutationLease,
    )> {
        use crate::serverless_client::{UNVERIFIED, continuity::Recovery, daemon_pool};
        use anyhow::{Context, ensure};

        self.ensure_vacant()?;
        ensure!(
            cfg!(target_os = "linux")
                && self.existing().await.is_none()
                && owner.provider_handle().name() == "serverless",
            UNVERIFIED
        );
        daemon_pool::launch_provider(&crate::server::socket_path())?;
        let cwd = std::path::Path::new(working_dir.context(UNVERIFIED)?);
        let lease = owner.claim_runtime_mutation()?;
        #[cfg(all(test, target_os = "linux"))]
        if let Some(gate) = self.manager.before_relay_lock.get() {
            gate.notified().await;
        }
        let (mut reader, session, digest) =
            super::run_blocking_io(|| Recovery::for_relay_reload(&self.session_id, cwd))?;
        ensure!(
            digest == expected && session.is_canary() == selfdev,
            UNVERIFIED
        );
        let Ok(Ok(_)) = tokio::time::timeout(
            std::time::Duration::from_secs(12),
            reader.authenticate_reload(&session),
        )
        .await
        else {
            // Neither a timeout nor a failed challenge authorizes restoration.
            anyhow::bail!(UNVERIFIED);
        };
        let previous =
            super::run_blocking_io(|| owner.restore_relay_snapshot(session, &mut reader))?;
        Ok((Arc::new(Mutex::new(owner)), previous, selfdev, lease))
    }

    /// Taking an Agent by value prevents restoration through a published Arc.
    pub(super) async fn restore_new(
        &self,
        mut owner: Agent,
        selfdev: bool,
    ) -> Result<(
        AgentHandle,
        crate::session::SessionStatus,
        bool,
        crate::agent::RuntimeMutationLease,
    )> {
        self.ensure_vacant()?;
        let lease = owner.claim_runtime_mutation()?;
        let previous =
            super::run_blocking_io(|| owner.restore_session_for_view(&self.session_id, selfdev))?;
        let is_canary = owner.is_canary();
        Ok((Arc::new(Mutex::new(owner)), previous, is_canary, lease))
    }

    pub(super) async fn refresh_stale(&self, working_dir: Option<&str>) -> Result<()> {
        if let Some(existing) = self.existing().await
            && let Ok(mut owner) = existing.try_lock()
            && owner.session_copy_is_stale()
        {
            let _lease = owner.claim_runtime_mutation()?;
            super::run_blocking_io(|| {
                owner.restore_session_deferring_save(&self.session_id, working_dir)
            })?;
            super::run_blocking_io(|| owner.persist_restored_session());
        }
        Ok(())
    }

    /// Must precede restoration, which itself may persist session state.
    pub(super) fn ensure_vacant(&self) -> Result<()> {
        let mut owners = self
            .manager
            .owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        owners.retain(|_, owner| owner.strong_count() > 0);
        let closed_owner = owners
            .get(&self.session_id)
            .and_then(Weak::upgrade)
            .is_some_and(|owner| owner.try_lock().is_ok_and(|agent| agent.is_closed()));
        if closed_owner {
            owners.remove(&self.session_id);
        } else if owners
            .get(&self.session_id)
            .and_then(Weak::upgrade)
            .is_some()
        {
            bail!(SessionOwned(self.session_id.clone()));
        }
        Ok(())
    }

    pub(super) async fn existing(&self) -> Option<AgentHandle> {
        self.manager
            .agents
            .read()
            .await
            .get(&self.session_id)
            .cloned()
    }

    /// The map write guard fences new handle clones. Only the map and the
    /// sweeper may own a handle when it is removed.
    pub(super) fn try_unload(&self, expected: &AgentHandle, detach: impl FnOnce() -> bool) -> bool {
        let Ok(mut agents) = self.manager.agents.try_write() else {
            return false;
        };
        if !agents
            .get(&self.session_id)
            .is_some_and(|agent| Arc::ptr_eq(agent, expected))
            || Arc::strong_count(expected) != 2
            || !detach()
        {
            return false;
        }
        self.manager
            .unloaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(self.session_id.clone());
        agents.remove(&self.session_id);
        self.manager
            .observers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.session_id);
        self.manager
            .idle_eviction_count
            .fetch_add(1, Ordering::Relaxed);
        true
    }

    pub(super) async fn publish(&self, agent: AgentHandle) -> Result<()> {
        self.publish_rekeyed(None, agent).await
    }

    async fn publish_rekeyed(&self, old_id: Option<&str>, agent: AgentHandle) -> Result<()> {
        let (observer, provider) = {
            let owner = agent
                .try_lock()
                .map_err(|_| anyhow::anyhow!("Cannot publish a busy runtime"))?;
            if owner.session_id() != self.session_id {
                bail!(
                    "Runtime identity does not match reserved session {}",
                    self.session_id
                );
            }
            (SessionObservers::new(&owner), owner.provider_handle())
        };
        let mut agents = self.manager.agents.write().await;
        let mut owners = self
            .manager
            .owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        owners.retain(|_, owner| owner.strong_count() > 0);
        if let Some(owner) = owners.get(&self.session_id).and_then(Weak::upgrade)
            && !Arc::ptr_eq(&owner, &agent)
        {
            if owner.try_lock().is_ok_and(|closed| closed.is_closed()) {
                owners.remove(&self.session_id);
            } else {
                bail!(SessionOwned(self.session_id.clone()));
            }
        }
        if let Some(owner) = agents.get(&self.session_id)
            && !Arc::ptr_eq(owner, &agent)
        {
            bail!("Session {} already has a runtime owner", self.session_id);
        }
        if let Some((other_id, _)) = agents.iter().find(|(id, owner)| {
            id.as_str() != self.session_id
                && Some(id.as_str()) != old_id
                && Arc::ptr_eq(owner, &agent)
        }) {
            bail!("Runtime is already published as {other_id}; an explicit rekey is required");
        }
        if let Some(old_id) = old_id.filter(|id| *id != self.session_id) {
            if !agents
                .get(old_id)
                .is_some_and(|owner| Arc::ptr_eq(owner, &agent))
            {
                bail!("Cannot rekey session {old_id}: runtime owner changed");
            }
            agents.remove(old_id);
            owners.remove(old_id);
            self.manager
                .observers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(old_id);
        }
        self.manager
            .observers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(self.session_id.clone(), observer);
        owners.insert(self.session_id.clone(), Arc::downgrade(&agent));
        self.manager.forget_idle_unloaded(&self.session_id);
        register_session_provider(&self.session_id, &provider);
        agents.insert(self.session_id.clone(), agent);
        Ok(())
    }
}
