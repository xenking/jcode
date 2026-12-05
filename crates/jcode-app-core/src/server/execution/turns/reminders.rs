use super::{LiveTurnSwarmContext, idle_live_agent, spawn_live_turn, wake_input};
use crate::server::{ServerHandles, SessionAgents};
use crate::todo::await_dependency::now_unix_ms as now_ms;
use anyhow::Result;
use jcode_session_types::{StoredDisplayRole, WakeKind, WakeKinds};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::server) struct AwaitMember {
    pub id: String,
    pub name: String,
    pub status: String,
    pub activity_ms: Option<u64>,
    pub stalled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::server) enum Snapshot {
    Await(Vec<AwaitMember>),
    Todo {
        summary: String,
        text: String,
    },
    Background {
        kind: WakeKind,
        summary: String,
        text: String,
    },
    WorkerStall {
        worker: String,
        summary: String,
        text: String,
    },
}

impl Snapshot {
    fn kind(&self) -> WakeKind {
        match self {
            Self::Await(_) => WakeKind::AwaitPending,
            Self::Todo { .. } => WakeKind::TodoReminder,
            Self::Background { kind, .. } => *kind,
            Self::WorkerStall { .. } => WakeKind::WorkerStalled,
        }
    }

    fn summary(&self) -> String {
        match self {
            Self::Await(members) => members
                .iter()
                .map(|member| {
                    let status = if member.stalled {
                        "stalled"
                    } else {
                        &member.status
                    };
                    format!("{} {status}", member.name)
                })
                .collect::<Vec<_>>()
                .join(", "),
            Self::Todo { summary, .. }
            | Self::Background { summary, .. }
            | Self::WorkerStall { summary, .. } => summary.clone(),
        }
    }

    fn text(&self) -> String {
        match self {
            Self::Await(_) => format!(
                "Awaited members: {}. The awaits are still active. Review new progress or stalls. Leave healthy work running.",
                self.summary()
            ),
            Self::Todo { text, .. }
            | Self::Background { text, .. }
            | Self::WorkerStall { text, .. } => text.clone(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Item {
    first_seen_ms: u64,
    snapshot: Snapshot,
}

#[derive(Default, Serialize, Deserialize)]
struct Queue {
    deadline_ms: u64,
    items: BTreeMap<String, Item>,
    delivered: BTreeMap<String, Snapshot>,
    last_await_ms: Option<u64>,
}

impl Queue {
    fn pending(&self, now: u64, backstop: Option<u64>) -> BTreeMap<String, Snapshot> {
        let mut pending = BTreeMap::new();
        let mut awaited = BTreeMap::<String, AwaitMember>::new();
        for (key, item) in &self.items {
            match &item.snapshot {
                Snapshot::Await(members) => {
                    for member in members {
                        let entry = awaited
                            .entry(member.id.clone())
                            .or_insert_with(|| member.clone());
                        if member.activity_ms >= entry.activity_ms {
                            *entry = member.clone();
                        }
                    }
                }
                snapshot if self.delivered.get(key) != Some(snapshot) => {
                    pending.insert(key.clone(), snapshot.clone());
                }
                _ => {}
            }
        }
        if !awaited.is_empty() {
            let union = Snapshot::Await(awaited.into_values().collect());
            let backstop_due = backstop
                .zip(self.last_await_ms)
                .is_some_and(|(wait, last)| now.saturating_sub(last) >= wait);
            if self.delivered.get("await") != Some(&union) || backstop_due {
                pending.insert("await".into(), union);
            }
        }
        pending
    }

    fn advance(&mut self, now: u64, interval: u64, delivered: BTreeMap<String, Snapshot>) {
        self.deadline_ms = now.saturating_add(interval);
        if delivered.contains_key("await") {
            self.last_await_ms = Some(now);
        }
        self.delivered
            .extend(delivered.into_iter().filter(|(subject, _)| {
                if subject == "await" {
                    self.items
                        .values()
                        .any(|item| matches!(item.snapshot, Snapshot::Await(_)))
                } else {
                    self.items.contains_key(subject) && subject != "todo-review"
                }
            }));
    }
}

static LOCK: LazyLock<Mutex<()>> = LazyLock::new(Mutex::default);
static CHANGED: Notify = Notify::const_new();

fn interval_ms() -> Option<u64> {
    let minutes = crate::config::config().server.reminder_interval_minutes;
    (minutes > 0).then(|| minutes.saturating_mul(60_000))
}

fn directory() -> Result<PathBuf> {
    // Share the deferred-wake store and its stop lifecycle. Keep queue records
    // out of the immediate-delivery reader's one-wake-per-file scan.
    Ok(super::deferred_wake::directory()?.join("reminders"))
}

fn path(session: &str) -> Result<PathBuf> {
    anyhow::ensure!(
        crate::todo::store::is_safe_session_id(session),
        "invalid reminder session ID"
    );
    Ok(directory()?.join(format!("{session}.json")))
}

fn modify(session: &str, update: impl FnOnce(&mut Queue) -> bool) -> Result<()> {
    let _lock = LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("reminder store lock poisoned"))?;
    let path = path(session)?;
    let mut queue = if path.try_exists()? {
        crate::storage::read_json(&path)?
    } else {
        Queue::default()
    };
    if update(&mut queue) {
        if queue.items.is_empty() {
            super::deferred_wake::remove(&path)?;
        } else {
            crate::storage::write_json_secret_cache(&path, &queue)?;
        }
        CHANGED.notify_one();
    }
    Ok(())
}

fn log_error(result: Result<()>, session: &str) {
    if let Err(error) = result {
        crate::logging::error(&format!("Cannot update reminders for {session}: {error:#}"));
    }
}

pub(in crate::server) fn register(session: &str, subject: String, snapshot: Snapshot) {
    let Some(interval) = interval_ms() else {
        return;
    };
    let now = now_ms();
    log_error(
        modify(session, |queue| {
            if queue
                .items
                .get(&subject)
                .is_some_and(|item| item.snapshot == snapshot)
            {
                return false;
            }
            if queue.items.is_empty() {
                queue.deadline_ms = now.saturating_add(interval);
            }
            queue
                .items
                .entry(subject)
                .and_modify(|item| item.snapshot = snapshot.clone())
                .or_insert(Item {
                    first_seen_ms: now,
                    snapshot,
                });
            true
        }),
        session,
    );
}

pub(in crate::server) fn remove_subject(session: &str, subject: &str) {
    log_error(
        modify(session, |queue| {
            let Some(item) = queue.items.remove(subject) else {
                return false;
            };
            if matches!(item.snapshot, Snapshot::Await(_)) {
                if !queue
                    .items
                    .values()
                    .any(|item| matches!(item.snapshot, Snapshot::Await(_)))
                {
                    queue.delivered.remove("await");
                    queue.last_await_ms = None;
                }
            } else {
                queue.delivered.remove(subject);
            }
            true
        }),
        session,
    );
}

pub(in crate::server) fn cancel(session: &str) -> Result<()> {
    modify(session, |queue| {
        let had_items = !queue.items.is_empty();
        queue.items.clear();
        had_items
    })
}

pub(crate) fn reset_timer(session: &str) {
    let Some(interval) = interval_ms() else {
        return;
    };
    log_error(
        modify(session, |queue| {
            if queue.items.is_empty() {
                return false;
            }
            queue.deadline_ms = now_ms().saturating_add(interval);
            true
        }),
        session,
    );
}

fn queues() -> Result<Vec<(String, Queue)>> {
    let path = directory()?;
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    let mut queues = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let file = entry?.path();
        if file.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        if let Some(session) = file.file_stem().and_then(|name| name.to_str()) {
            match crate::storage::read_json(&file) {
                Ok(queue) => queues.push((session.to_owned(), queue)),
                Err(error) => crate::logging::debug(&format!(
                    "Cannot read reminder queue for {session}: {error:#}"
                )),
            }
        }
    }
    Ok(queues)
}

fn scan_queues() -> Vec<(String, Queue)> {
    match queues() {
        Ok(queues) => queues,
        Err(error) => {
            crate::logging::warn(&format!("Cannot scan deferred reminders: {error:#}"));
            Vec::new()
        }
    }
}

pub(in crate::server) fn start(
    handles: &ServerHandles,
    shutdown: tokio_util::sync::CancellationToken,
) {
    let Some(interval) = interval_ms() else {
        return;
    };
    let backstop = crate::config::config().server.reminder_backstop_minutes;
    let backstop = (backstop > 0).then(|| backstop.saturating_mul(60_000));
    let sessions = handles.sessions.clone();
    let swarm = LiveTurnSwarmContext::new(
        &handles.swarm_state.members,
        &handles.swarm_state.swarms_by_id,
        &handles.event_history,
        &handles.event_counter,
        &handles.swarm_event_tx,
    );
    tokio::spawn(async move {
        // An overdue persisted queue waits a fresh interval on daemon reload.
        let startup = now_ms();
        let mut startup_deadlines = scan_queues()
            .into_iter()
            .filter_map(|(id, queue)| (queue.deadline_ms <= startup).then_some(id))
            .collect::<std::collections::HashSet<_>>();
        loop {
            let mut delay: Option<u64> = None;
            for (session, queue) in scan_queues() {
                let now = now_ms();
                let deadline = if startup_deadlines.contains(&session) {
                    queue.deadline_ms.max(startup.saturating_add(interval))
                } else {
                    queue.deadline_ms
                };
                let next = if deadline <= now {
                    startup_deadlines.remove(&session);
                    if flush(&session, queue, &sessions, &swarm, now, interval, backstop).await {
                        interval
                    } else if crate::turn_cancel_registry::has_active_turn(&session) {
                        1_000
                    } else {
                        30_000
                    }
                } else {
                    deadline - now
                };
                delay = Some(delay.map_or(next, |delay| delay.min(next)));
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = CHANGED.notified() => {},
                _ = async {
                    match delay {
                        Some(delay) => tokio::time::sleep(Duration::from_millis(delay)).await,
                        None => std::future::pending().await,
                    }
                } => {},
            }
        }
    });
}

async fn flush(
    session: &str,
    mut queue: Queue,
    sessions: &SessionAgents,
    swarm: &LiveTurnSwarmContext,
    now: u64,
    interval: u64,
    backstop: Option<u64>,
) -> bool {
    let expired_stalls = queue
        .items
        .iter()
        .filter_map(|(subject, item)| match &item.snapshot {
            Snapshot::WorkerStall { worker, .. }
                if crate::server::swarm_watchdog::stalled_for_secs(worker).is_none() =>
            {
                Some(subject.clone())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    for subject in expired_stalls {
        remove_subject(session, &subject);
        queue.items.remove(&subject);
    }
    let pending = queue.pending(now, backstop);
    if !pending.is_empty() {
        let Some(agent) = idle_live_agent(session, sessions, &swarm.members).await else {
            return false;
        };
        // An owner/completion turn may have reset the deadline while we waited for admission.
        let current = path(session).and_then(|path| crate::storage::read_json::<Queue>(&path));
        let Ok(current) = current else { return true };
        if current.deadline_ms > now || current.pending(now, backstop) != pending {
            return false;
        }
        let (kinds, message) = digest(&pending);
        if crate::config::config().server.wake_mode == crate::config::WakeMode::External {
            drop(agent);
            if !crate::server::background_tasks::emit_external_wake(
                session,
                "reminder_digest",
                &message,
                &swarm.members,
            )
            .await
            {
                return false;
            }
        } else {
            let mut input = wake_input(&message, None);
            input.display_role = Some(StoredDisplayRole::AutomaticWake(kinds));
            if !spawn_live_turn(session, agent, input, swarm.clone(), None).await {
                return false;
            }
        }
        if pending.contains_key("todo-review") {
            if let Err(error) = crate::todo::take_long_session_review_if_due(session) {
                crate::logging::warn(&format!(
                    "Cannot mark long-session review delivered for {session}: {error:#}"
                ));
            }
            remove_subject(session, "todo-review");
        }
    }
    log_error(
        modify(session, |current| {
            if current.items.is_empty() || current.deadline_ms != queue.deadline_ms {
                return false;
            }
            current.advance(now, interval, pending);
            true
        }),
        session,
    );
    true
}

#[cfg(test)]
pub(in crate::server) fn deadline(session: &str) -> Option<u64> {
    crate::storage::read_json::<Queue>(&path(session).ok()?)
        .ok()
        .map(|queue| queue.deadline_ms)
}

#[cfg(test)]
pub(in crate::server) async fn flush_at(
    session: &str,
    sessions: &SessionAgents,
    swarm: &LiveTurnSwarmContext,
    now: u64,
) -> bool {
    let queue = crate::storage::read_json::<Queue>(&path(session).unwrap()).unwrap();
    now >= queue.deadline_ms
        && flush(
            session,
            queue,
            sessions,
            swarm,
            now,
            900_000,
            Some(7_200_000),
        )
        .await
}

fn digest(snapshots: &BTreeMap<String, Snapshot>) -> (WakeKinds, String) {
    let mut kinds = WakeKinds::default();
    let mut groups = BTreeMap::<WakeKind, Vec<&Snapshot>>::new();
    for snapshot in snapshots.values() {
        groups.entry(snapshot.kind()).or_default().push(snapshot);
    }
    let mut summaries = Vec::new();
    let mut details = Vec::new();
    for (kind, group) in groups {
        kinds.insert(kind);
        let summary = group
            .iter()
            .map(|snapshot| snapshot.summary())
            .collect::<Vec<_>>()
            .join(", ");
        summaries.push(format!("{} · {summary}", kind.label()));
        details.extend(group.into_iter().map(Snapshot::text));
    }
    (
        kinds,
        format!("{}\n\n{}", summaries.join(" · "), details.join("\n\n")),
    )
}
