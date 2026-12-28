use crate::durable_state::now_unix_ms as now_ms;
use crate::wake_store::{directory as wake_directory, remove};
use anyhow::Result;
use jcode_session_types::{WakeKind, WakeKinds};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use tokio::sync::Notify;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AwaitMember {
    pub id: String,
    pub name: String,
    pub status: String,
    pub activity_ms: Option<u64>,
    pub stalled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Snapshot {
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
}

impl Snapshot {
    fn kind(&self) -> WakeKind {
        match self {
            Self::Await(_) => WakeKind::AwaitPending,
            Self::Todo { .. } => WakeKind::TodoReminder,
            Self::Background { kind, .. } => *kind,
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
            Self::Todo { summary, .. } | Self::Background { summary, .. } => summary.clone(),
        }
    }

    fn details(&self) -> Option<&str> {
        match self {
            Self::Await(_) => None,
            Self::Todo { text, .. } | Self::Background { text, .. } => Some(text),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Item {
    first_seen_ms: u64,
    snapshot: Snapshot,
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Queue {
    deadline_ms: u64,
    items: BTreeMap<String, Item>,
    delivered: BTreeMap<String, Snapshot>,
    last_await_ms: Option<u64>,
}

impl Queue {
    pub(crate) fn deadline(&self) -> u64 {
        self.deadline_ms
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn awaits_delivery(&self, subject: &str) -> bool {
        self.items
            .get(subject)
            .is_some_and(|item| self.delivered.get(subject) != Some(&item.snapshot))
    }

    fn register_subject(
        &mut self,
        subject: String,
        snapshot: Snapshot,
        now: u64,
        interval: u64,
    ) -> bool {
        if self
            .items
            .get(&subject)
            .is_some_and(|item| item.snapshot == snapshot)
        {
            return false;
        }
        if self.items.is_empty() {
            self.deadline_ms = now.saturating_add(interval);
        }
        self.items
            .entry(subject)
            .and_modify(|item| item.snapshot = snapshot.clone())
            .or_insert(Item {
                first_seen_ms: now,
                snapshot,
            });
        true
    }

    fn clear(&mut self) -> bool {
        let had_items = !self.items.is_empty();
        self.items.clear();
        had_items
    }

    fn reset_deadline(&mut self, now: u64, interval: u64) -> bool {
        if self.items.is_empty() {
            return false;
        }
        self.deadline_ms = now.saturating_add(interval);
        true
    }

    pub(crate) fn prepare(
        mut self,
        session: &str,
        now: u64,
        backstop: Option<u64>,
        task_still_stalled: impl Fn(&str) -> bool,
    ) -> PendingReminders {
        let expired = self
            .items
            .iter()
            .filter_map(|(subject, item)| match &item.snapshot {
                Snapshot::Background {
                    kind: WakeKind::BackgroundStalled,
                    ..
                } => subject
                    .strip_prefix("bg-stalled:")
                    .filter(|task| !task_still_stalled(task))
                    .map(|_| subject.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        for subject in expired {
            remove_subject(session, &subject);
            self.forget_subject(&subject);
        }
        PendingReminders {
            deadline_ms: self.deadline_ms,
            snapshots: self.pending(now, backstop),
            now,
            backstop,
        }
    }

    fn forget_subject(&mut self, subject: &str) -> bool {
        let Some(item) = self.items.remove(subject) else {
            return false;
        };
        if matches!(item.snapshot, Snapshot::Await(_)) {
            if !self
                .items
                .values()
                .any(|item| matches!(item.snapshot, Snapshot::Await(_)))
            {
                self.delivered.remove("await");
                self.last_await_ms = None;
            }
        } else {
            self.delivered.remove(subject);
        }
        true
    }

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

    fn acknowledge(
        &mut self,
        expected_deadline: u64,
        now: u64,
        interval: u64,
        snapshots: BTreeMap<String, Snapshot>,
    ) -> bool {
        if self.items.is_empty() || self.deadline_ms != expected_deadline {
            return false;
        }
        self.advance(now, interval, snapshots);
        true
    }
}

static LOCK: LazyLock<Mutex<()>> = LazyLock::new(Mutex::default);
static CHANGED: Notify = Notify::const_new();

pub(crate) fn interval_ms() -> Option<u64> {
    let minutes = crate::config::config().server.reminder_interval_minutes;
    (minutes > 0).then(|| minutes.saturating_mul(60_000))
}

fn directory() -> Result<PathBuf> {
    Ok(wake_directory()?.join("reminders"))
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
        if queue.is_empty() {
            remove(&path)?;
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

pub(crate) fn register(session: &str, subject: String, snapshot: Snapshot) {
    let Some(interval) = interval_ms() else {
        return;
    };
    let now = now_ms();
    log_error(
        modify(session, |queue| {
            queue.register_subject(subject, snapshot, now, interval)
        }),
        session,
    );
}

pub(crate) fn remove_subject(session: &str, subject: &str) {
    log_error(
        modify(session, |queue| queue.forget_subject(subject)),
        session,
    );
}

pub(crate) fn cancel(session: &str) -> Result<()> {
    modify(session, Queue::clear)
}

pub(crate) fn reset_timer(session: &str) {
    let Some(interval) = interval_ms() else {
        return;
    };
    log_error(
        modify(session, |queue| queue.reset_deadline(now_ms(), interval)),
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

pub(crate) fn scan_queues() -> Vec<(String, Queue)> {
    match queues() {
        Ok(queues) => queues,
        Err(error) => {
            crate::logging::warn(&format!("Cannot scan deferred reminders: {error:#}"));
            Vec::new()
        }
    }
}

fn digest(snapshots: &BTreeMap<String, Snapshot>) -> (WakeKinds, String) {
    let mut kinds = WakeKinds::default();
    let mut groups = BTreeMap::<WakeKind, Vec<(&str, &Snapshot)>>::new();
    for (subject, snapshot) in snapshots {
        groups
            .entry(snapshot.kind())
            .or_default()
            .push((subject, snapshot));
    }
    let mut summaries = Vec::new();
    let mut details = Vec::new();
    for (kind, group) in groups {
        kinds.insert(kind);
        let mut subjects = Vec::with_capacity(group.len());
        for (subject, snapshot) in group {
            let mut summary = snapshot.summary();
            if kind == WakeKind::BackgroundElapsed
                && let Some(task_id) = subject.strip_prefix("bg-elapsed:")
            {
                summary.push_str(&format!(" (`bg action=\"output\" task_id={task_id:?}`)"));
            } else if let Some(text) = snapshot.details() {
                details.push(text);
            }
            subjects.push(summary);
        }
        summaries.push(format!("{} · {}", kind.label(), subjects.join(", ")));
    }
    let mut text = summaries.join(" · ");
    if !details.is_empty() {
        text.push_str("\n\n");
        text.push_str(&details.join("\n\n"));
    }
    (kinds, text)
}

fn load(session: &str) -> Result<Queue> {
    crate::storage::read_json(&path(session)?)
}

pub(crate) fn todo_awaits_delivery(session: &str) -> bool {
    load(session).is_ok_and(|queue| queue.awaits_delivery("todo"))
}

#[cfg(test)]
pub(crate) fn load_for_test(session: &str) -> Result<Queue> {
    load(session)
}

pub(crate) struct PendingReminders {
    deadline_ms: u64,
    snapshots: BTreeMap<String, Snapshot>,
    now: u64,
    backstop: Option<u64>,
}

impl PendingReminders {
    pub(crate) fn elapsed_review_tasks(&self) -> impl Iterator<Item = &str> {
        self.snapshots
            .keys()
            .filter_map(|subject| subject.strip_prefix("bg-elapsed:"))
    }

    pub(crate) fn needs_turn(&self) -> bool {
        // Plan maintenance may ride along with actionable news. It is not by
        // itself a reason to reopen an idle session and spend another request.
        self.snapshots
            .keys()
            .any(|subject| subject != "todo-review")
    }

    pub(crate) fn message_if_due(
        &self,
        session: &str,
    ) -> Result<Option<(WakeKinds, String, bool)>> {
        let current = load(session)?;
        if current.deadline() > self.now
            || current.pending(self.now, self.backstop) != self.snapshots
        {
            return Ok(None);
        }
        let (kinds, text) = digest(&self.snapshots);
        Ok(Some((
            kinds,
            text,
            self.snapshots.contains_key("todo-review"),
        )))
    }

    pub(crate) fn acknowledge(self, session: &str, interval: u64) {
        log_error(
            modify(session, |current| {
                current.acknowledge(self.deadline_ms, self.now, interval, self.snapshots)
            }),
            session,
        );
    }
}

pub(crate) async fn changed() {
    CHANGED.notified().await;
}
