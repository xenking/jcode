use crate::durable_state::{
    hashed_request_key, load_json_state, now_unix_ms, save_json_state, state_dir,
};
use crate::protocol::{AwaitedMemberStatus, ServerEvent};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{RwLock, mpsc, watch};

const AWAIT_MEMBERS_DIR: &str = "jcode-await-members";
const STOPPED_MEMBERS_DIR: &str = "jcode-await-stopped-members";
const FINAL_STATE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const PENDING_STATE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
static STATE_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
static STOPPED_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
static COMPLETIONS: std::sync::LazyLock<watch::Sender<()>> =
    std::sync::LazyLock::new(|| watch::channel(()).0);

/// Terminal results whose durable commit failed (disk full, read-only state
/// dir). The in-memory result is authoritative for this process: the wake is
/// delivered anyway, readers see the wait as resolved, and every read retries
/// the write so the marker lands once the filesystem recovers.
///
/// Keyed by the state file path, so a result is only ever visible to, and
/// flushed into, the state directory it was meant for.
static UNPERSISTED_FINALS: std::sync::Mutex<
    Option<HashMap<std::path::PathBuf, PersistedAwaitMembersState>>,
> = std::sync::Mutex::new(None);

fn with_unpersisted<R>(
    f: impl FnOnce(&mut HashMap<std::path::PathBuf, PersistedAwaitMembersState>) -> R,
) -> R {
    let mut guard = UNPERSISTED_FINALS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(guard.get_or_insert_with(HashMap::new))
}

/// Retry committing every held result. A superseded or already-final disk
/// record means the result no longer needs holding.
fn flush_unpersisted() {
    with_unpersisted(|held| {
        if held.is_empty() {
            return;
        }
        let mut committed = false;
        held.retain(|path, entry| {
            if is_stale(entry) {
                return false;
            }
            let disk = crate::storage::read_json::<PersistedAwaitMembersState>(path).ok();
            if disk.is_some_and(|disk| {
                disk.created_at_unix_ms > entry.created_at_unix_ms
                    || (disk.created_at_unix_ms == entry.created_at_unix_ms
                        && disk.final_response.is_some())
            }) {
                return false;
            }
            if crate::storage::write_json(path, &*entry).is_ok() {
                committed = true;
                return false;
            }
            true
        });
        if committed {
            invalidate_pending_scan();
        }
    });
}

fn unpersisted_final(key: &str) -> Option<PersistedAwaitMembersState> {
    let path = crate::durable_state::state_path(AWAIT_MEMBERS_DIR, key);
    with_unpersisted(|held| held.get(&path).cloned())
}

pub(crate) fn subscribe_await_completion() -> watch::Receiver<()> {
    COMPLETIONS.subscribe()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoppedMember {
    pub session_id: String,
    pub friendly_name: Option<String>,
}

fn save_stopped_member(swarm_id: &str, identifier: &str, stopped: &StoppedMember) {
    let key = hashed_request_key(identifier, "stopped-member", &[swarm_id.to_owned()]);
    save_json_state(STOPPED_MEMBERS_DIR, &key, stopped, "stopped swarm member");
}

pub(super) fn remember_terminal_swarm_departure(swarm_id: &str, session_id: &str) {
    use crate::session::{Session, SessionStatus};
    let _write = STOPPED_WRITE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if stopped_member(swarm_id, session_id).is_none()
        && Session::load_startup_stub(session_id).is_ok_and(|session| {
            matches!(
                session.status(),
                SessionStatus::Closed | SessionStatus::Crashed { .. } | SessionStatus::Error { .. }
            )
        })
    {
        save_stopped_member(
            swarm_id,
            session_id,
            &StoppedMember {
                session_id: session_id.to_owned(),
                friendly_name: None,
            },
        );
    }
}

pub(super) fn record_stopped_member(
    swarm_id: &str,
    session_id: &str,
    friendly_name: Option<String>,
    unique_name: bool,
) {
    let stopped = StoppedMember {
        session_id: session_id.to_owned(),
        friendly_name,
    };
    let mut identifiers = vec![session_id];
    if unique_name
        && let Some(name) = stopped.friendly_name.as_deref()
        && name != session_id
    {
        identifiers.push(name);
    }
    {
        let _write = STOPPED_WRITE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for identifier in identifiers {
            save_stopped_member(swarm_id, identifier, &stopped);
        }
    }

    // Swarm-wide waits track live membership (including late joiners).
    // Retain departures in the waiting generation, not the live registry.
    let _guard = STATE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let now = now_unix_ms();
    for mut state in scan_pending_await_members_including_expired() {
        if state.swarm_id == swarm_id
            && state.session_id != session_id
            && state.requested_ids.is_empty()
            && state.deadline_unix_ms > now
            && !state
                .stopped_members
                .iter()
                .any(|member| member.session_id == session_id)
        {
            state.stopped_members.push(stopped.clone());
            save_state_unlocked(&state);
        }
    }
}

pub(super) fn stopped_member(swarm_id: &str, identifier: &str) -> Option<(String, Option<String>)> {
    let key = hashed_request_key(identifier, "stopped-member", &[swarm_id.to_owned()]);
    let stopped: StoppedMember = load_json_state(STOPPED_MEMBERS_DIR, &key, |_| false)?;
    Some((stopped.session_id, stopped.friendly_name))
}

/// A live member joining again invalidates its old lookup tombstones.
pub(super) fn forget_stopped_member(swarm_id: &str, session_id: &str) {
    let _write = STOPPED_WRITE
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let Some((_, name)) = stopped_member(swarm_id, session_id) else {
        return;
    };
    for identifier in std::iter::once(session_id).chain(name.as_deref()) {
        if stopped_member(swarm_id, identifier).is_some_and(|(id, _)| id == session_id) {
            let key = hashed_request_key(identifier, "stopped-member", &[swarm_id.to_owned()]);
            let path = crate::durable_state::state_path(STOPPED_MEMBERS_DIR, &key);
            if let Err(error) = std::fs::remove_file(path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                crate::logging::warn(&format!("Could not clear stopped swarm member: {error}"));
            }
        }
    }
}

#[test]
fn partial_await_record_loads_without_resuming_an_unidentifiable_swarm() {
    let record = serde_json::json!({
        "key": "wait", "session_id": "session", "created_at_unix_ms": 1,
        "deadline_unix_ms": u64::MAX, "background": true, "final_response": null
    });
    let state: PersistedAwaitMembersState = serde_json::from_value(record).unwrap();
    assert!(!state.is_pending());
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedAwaitMembersResult {
    pub completed: bool,
    pub members: Vec<AwaitedMemberStatus>,
    pub summary: String,
    pub resolved_at_unix_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedAwaitMembersState {
    pub key: String,
    pub session_id: String,
    #[serde(default)]
    pub swarm_id: String,
    #[serde(default)]
    pub target_status: Vec<String>,
    #[serde(default)]
    pub requested_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) stopped_members: Vec<StoppedMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub created_at_unix_ms: u64,
    pub deadline_unix_ms: u64,
    /// When true, the wait runs as a detached background watcher that delivers
    /// its result via notify/wake instead of blocking the requesting turn.
    /// Background watchers are auto-resumed at server startup after a reload.
    #[serde(default)]
    pub background: bool,
    /// Surface a completion notification card to attached clients.
    #[serde(default = "default_true")]
    pub notify: bool,
    /// Wake an idle requesting agent on completion (or soft-interrupt if busy).
    #[serde(default = "default_true")]
    pub wake: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_response: Option<PersistedAwaitMembersResult>,
}

fn default_true() -> bool {
    true
}

impl PersistedAwaitMembersState {
    pub fn dependency_id(&self) -> String {
        crate::todo::await_dependency::dependency_id(&self.key, self.created_at_unix_ms)
    }

    pub fn is_pending(&self) -> bool {
        self.final_response.is_none() && !self.swarm_id.is_empty()
    }

    pub fn remaining_timeout(&self) -> Duration {
        let now = now_unix_ms();
        Duration::from_millis(self.deadline_unix_ms.saturating_sub(now))
    }
}

#[derive(Clone)]
struct AwaitMembersWaiter {
    request_id: u64,
    client_event_tx: mpsc::UnboundedSender<ServerEvent>,
}

#[derive(Clone, Default)]
pub(crate) struct AwaitMembersRuntime {
    active_keys: Arc<RwLock<HashSet<String>>>,
    waiters: Arc<RwLock<HashMap<String, Vec<AwaitMembersWaiter>>>>,
}

impl AwaitMembersRuntime {
    pub(super) async fn add_waiter(
        &self,
        key: &str,
        request_id: u64,
        client_event_tx: &mpsc::UnboundedSender<ServerEvent>,
    ) {
        let mut waiters = self.waiters.write().await;
        waiters
            .entry(key.to_string())
            .or_default()
            .push(AwaitMembersWaiter {
                request_id,
                client_event_tx: client_event_tx.clone(),
            });
    }

    pub(super) async fn mark_active_if_new(&self, key: &str) -> bool {
        let mut active = self.active_keys.write().await;
        active.insert(key.to_string())
    }

    pub(super) async fn clear_active(&self, key: &str) {
        self.active_keys.write().await.remove(key);
    }

    pub(super) async fn retain_open_waiters(&self, key: &str) -> usize {
        let mut waiters = self.waiters.write().await;
        let Some(entries) = waiters.get_mut(key) else {
            return 0;
        };
        entries.retain(|waiter| !waiter.client_event_tx.is_closed());
        let remaining = entries.len();
        if remaining == 0 {
            waiters.remove(key);
        }
        remaining
    }

    pub(super) async fn take_waiters(
        &self,
        key: &str,
    ) -> Vec<(u64, mpsc::UnboundedSender<ServerEvent>)> {
        self.waiters
            .write()
            .await
            .remove(key)
            .unwrap_or_default()
            .into_iter()
            .map(|waiter| (waiter.request_id, waiter.client_event_tx))
            .collect()
    }
}

fn is_stale(state: &PersistedAwaitMembersState) -> bool {
    let now = now_unix_ms();
    if let Some(final_response) = &state.final_response {
        now.saturating_sub(final_response.resolved_at_unix_ms) > FINAL_STATE_TTL.as_millis() as u64
    } else {
        now.saturating_sub(state.deadline_unix_ms) > PENDING_STATE_TTL.as_millis() as u64
    }
}

pub(super) fn request_key(
    session_id: &str,
    swarm_id: &str,
    requested_ids: &[String],
    target_status: &[String],
    mode: Option<&str>,
) -> String {
    let mut requested = requested_ids.to_vec();
    requested.sort();

    let mut target = target_status.to_vec();
    target.sort();

    hashed_request_key(
        session_id,
        "await_members",
        &[
            swarm_id.to_string(),
            requested.join("\u{1f}"),
            target.join("\u{1f}"),
            mode.unwrap_or("all").to_string(),
        ],
    )
}

pub(super) fn load_state(key: &str) -> Option<PersistedAwaitMembersState> {
    flush_unpersisted();
    let disk: Option<PersistedAwaitMembersState> =
        load_json_state(AWAIT_MEMBERS_DIR, key, is_stale);
    match (unpersisted_final(key), disk) {
        (Some(held), disk)
            if disk
                .as_ref()
                .is_none_or(|disk| held_supersedes(&held, disk)) =>
        {
            Some(held)
        }
        (_, disk) => disk,
    }
}

/// Whether a result held in memory is the latest word on a persisted record.
fn held_supersedes(held: &PersistedAwaitMembersState, disk: &PersistedAwaitMembersState) -> bool {
    held.created_at_unix_ms >= disk.created_at_unix_ms && disk.final_response.is_none()
}

pub(crate) fn save_state(state: &PersistedAwaitMembersState) {
    let _guard = STATE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let current = load_state(&state.key);
    if current.as_ref().is_some_and(|current| {
        current.created_at_unix_ms > state.created_at_unix_ms
            || (current.created_at_unix_ms == state.created_at_unix_ms
                && current.final_response.is_some())
    }) {
        return;
    }
    if let Some(current) = current.filter(|current| {
        current.created_at_unix_ms == state.created_at_unix_ms
            && !current.stopped_members.is_empty()
    }) {
        let mut state = state.clone();
        state.stopped_members = current.stopped_members;
        save_state_unlocked(&state);
    } else {
        save_state_unlocked(state);
    }
}

fn save_state_unlocked(state: &PersistedAwaitMembersState) {
    save_json_state(AWAIT_MEMBERS_DIR, &state.key, state, "await_members state");
    invalidate_pending_scan();
}

/// Subscribe only to the exact generation validated by the todo tool. A
/// completion racing this write must never be replaced with pending state.
pub(crate) fn subscribe_dependency(id: &str, session_id: &str) -> anyhow::Result<()> {
    set_dependency_delivery(id, session_id, true, true)
}

pub fn set_dependency_delivery(
    id: &str,
    session_id: &str,
    notify: bool,
    wake: bool,
) -> anyhow::Result<()> {
    let _guard = STATE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(dependency) = crate::todo::await_dependency::load(&crate::storage::runtime_dir(), id)
    else {
        return Ok(()); // It completed and was replaced after validation.
    };
    anyhow::ensure!(
        dependency.session_id == session_id,
        "Await dependency belongs to another session"
    );
    if let Some(mut state) = load_state(&dependency.key)
        && state.dependency_id() == id
        && state.is_pending()
    {
        state.notify = notify;
        state.wake = wake;
        save_state_unlocked(&state);
    }
    Ok(())
}

/// Snapshot of the await-state directory, reused while the directory is
/// unchanged. Every resume History asks for one session's pending awaits, and
/// rescanning hundreds of state files per client during a reconnect storm cost
/// tens of ms each. Writes in this process invalidate it directly, since the
/// directory mtime alone can miss same-tick updates.
struct PendingScan {
    dir: std::path::PathBuf,
    dir_mtime: Option<std::time::SystemTime>,
    built_at: std::time::Instant,
    states: Vec<PersistedAwaitMembersState>,
}

static PENDING_SCAN: std::sync::Mutex<Option<PendingScan>> = std::sync::Mutex::new(None);
const PENDING_SCAN_TTL: Duration = Duration::from_secs(5);

fn invalidate_pending_scan() {
    *PENDING_SCAN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

#[expect(
    clippy::too_many_arguments,
    reason = "pending await state mirrors persisted fields and existing call sites"
)]
pub(super) fn ensure_pending_state(
    key: &str,
    session_id: &str,
    swarm_id: &str,
    requested_ids: &[String],
    target_status: &[String],
    mode: Option<&str>,
    deadline_unix_ms: u64,
    background: bool,
    notify: bool,
    wake: bool,
) -> PersistedAwaitMembersState {
    let _guard = STATE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = load_state(key).filter(PersistedAwaitMembersState::is_pending) {
        return existing;
    }

    let state = PersistedAwaitMembersState {
        key: key.to_string(),
        session_id: session_id.to_string(),
        swarm_id: swarm_id.to_string(),
        target_status: target_status.to_vec(),
        requested_ids: requested_ids.to_vec(),
        stopped_members: Vec::new(),
        mode: mode.map(str::to_string),
        created_at_unix_ms: load_state(key)
            .map(|old| now_unix_ms().max(old.created_at_unix_ms.saturating_add(1)))
            .unwrap_or_else(now_unix_ms),
        deadline_unix_ms,
        background,
        notify,
        wake,
        final_response: None,
    };
    save_state_unlocked(&state);
    state
}

pub(super) fn persist_final_response(
    state: &PersistedAwaitMembersState,
    completed: bool,
    members: Vec<AwaitedMemberStatus>,
    summary: String,
) -> (PersistedAwaitMembersState, bool) {
    let _guard = STATE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let current = load_state(&state.key);
    let superseded = current
        .as_ref()
        .is_some_and(|current| current.created_at_unix_ms > state.created_at_unix_ms);
    let mut next = current
        .filter(|current| current.created_at_unix_ms == state.created_at_unix_ms)
        .unwrap_or_else(|| state.clone());
    if next.final_response.is_some() {
        return (next, false);
    }
    next.final_response = Some(PersistedAwaitMembersResult {
        completed,
        members,
        summary,
        resolved_at_unix_ms: now_unix_ms(),
    });
    if superseded {
        return (next, false);
    }
    // The terminal result is the durable delivery marker, but a lost wake is
    // worse than a duplicate one. If the marker cannot be committed (disk
    // full), deliver anyway and keep the result in memory: this process then
    // treats the wait as resolved, and every later read retries the write. A
    // restart before the retry succeeds may replay the wake from the
    // still-pending record, which is the accepted cost.
    let path = crate::durable_state::state_path(AWAIT_MEMBERS_DIR, &next.key);
    if let Err(error) = crate::storage::write_json(&path, &next) {
        crate::logging::warn(&format!(
            "Failed to persist await completion, delivering from memory: {error}"
        ));
        with_unpersisted(|held| held.insert(path.clone(), next.clone()));
    } else {
        with_unpersisted(|held| held.remove(&path));
    }
    invalidate_pending_scan();
    COMPLETIONS.send_replace(());
    (next, true)
}

pub fn pending_await_members_for_session(session_id: &str) -> Vec<PersistedAwaitMembersState> {
    let mut pending: Vec<PersistedAwaitMembersState> = all_pending_await_members()
        .into_iter()
        .filter(|state| state.session_id == session_id)
        .collect();
    pending.sort_by_key(|state| state.deadline_unix_ms);
    pending
}

/// Load every still-pending await state across all sessions, pruning stale
/// files as a side effect. Used both for per-session lookups and for resuming
/// backgrounded watchers after a server reload.
pub(super) fn all_pending_await_members() -> Vec<PersistedAwaitMembersState> {
    let now = now_unix_ms();
    all_pending_await_members_including_expired()
        .into_iter()
        .filter(|state| state.deadline_unix_ms > now)
        .collect()
}

/// Like [`all_pending_await_members`], but also returns pending states whose
/// deadline has already passed (still within the pending TTL). Startup resume
/// uses this so background awaits that expired while the server was down can
/// be finalized with a timeout instead of silently dropping the promised
/// notify/wake.
pub(super) fn all_pending_await_members_including_expired() -> Vec<PersistedAwaitMembersState> {
    let dir = state_dir(AWAIT_MEMBERS_DIR);
    let dir_mtime = std::fs::metadata(&dir)
        .and_then(|meta| meta.modified())
        .ok();
    {
        let guard = PENDING_SCAN
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(scan) = guard.as_ref()
            && scan.dir_mtime.is_some()
            && scan.dir == dir
            && scan.dir_mtime == dir_mtime
            && scan.built_at.elapsed() < PENDING_SCAN_TTL
        {
            return scan.states.clone();
        }
    }
    let states = scan_pending_await_members_including_expired();
    *PENDING_SCAN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(PendingScan {
        dir,
        dir_mtime,
        built_at: std::time::Instant::now(),
        states: states.clone(),
    });
    states
}

fn scan_pending_await_members_including_expired() -> Vec<PersistedAwaitMembersState> {
    flush_unpersisted();
    let dir = state_dir(AWAIT_MEMBERS_DIR);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut pending = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        // Atomic writes retain the previous generation as `.bak`. It is not
        // a second await: scanning it resurrects a pending wait after its
        // completed primary has expired, replaying old notifications forever.
        if !path.is_file() || path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }

        let Ok(state) = crate::storage::read_json::<PersistedAwaitMembersState>(&path) else {
            continue;
        };
        if path.file_stem().and_then(|stem| stem.to_str()) != Some(state.key.as_str()) {
            continue;
        }
        if is_stale(&state) {
            let _ = std::fs::remove_file(path);
            continue;
        }
        if state.is_pending()
            && !unpersisted_final(&state.key).is_some_and(|held| held_supersedes(&held, &state))
        {
            pending.push(state);
        }
    }

    pending
}
