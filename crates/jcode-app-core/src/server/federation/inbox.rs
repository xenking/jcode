//! The receiving side: durable receipts, the delivery hand-off and the event
//! stream each sending daemon reads back.
//!
//! One record per accepted operation, at `<dir>/<sender>/<op>.json`. The
//! record is the commit point: it holds the receipt, the inbox row (recipient
//! and message ID), the turn input and the wake's ID, which is the message ID.
//! It is written in one atomic rename before the sender sees a receipt.
//!
//! After the commit the inbox asks [`Wakes`] to queue the turn. Both steps are
//! keyed by the message ID, so a crash on either side of the commit converges:
//! before it, the sender retries the same operation; after
//! it, [`Inbox::settle`] finds the record unsettled and queues the wake again,
//! which is a no-op if the wake is queued or the transcript already holds the
//! input. A settled record is retired with a delivered or dropped event.

#![allow(clippy::result_large_err)]
use std::{
    collections::{BTreeMap, HashMap},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use jcode_federation_types::{
    Command, Cursor, DaemonId, Digest, DirectMessage, Event, EventKind, MessageId, OpId, Operation,
    Receipt, Refusal, RefusalKind, Reply, SessionKey,
};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use super::{Links, RemoteAddress, budget, presentation, roster::Roster};
use crate::server::live_turn::LiveTurnInput;

/// One message the receiver owes a turn in one local session.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Delivery {
    pub message: MessageId,
    pub session: SessionKey,
    pub input: LiveTurnInput,
}

/// Where a delivery stands, as the session runtime sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Progress {
    /// A wake is queued and will start a turn when the session can take one.
    Queued,
    /// The session's transcript holds the input.
    Delivered,
    /// The session is mid-turn, so its live transcript cannot be read yet.
    Busy,
    /// The session stopped or was deleted, so no turn will take the message.
    Gone,
    /// Neither queued nor delivered: the wake was never queued or was lost.
    Missing,
}

/// The session runtime, kept behind a trait so the commit and recovery rules
/// can be tested without one.
pub(super) trait Wakes: Send + Sync + 'static {
    fn session_exists(&self, session: &SessionKey) -> bool;
    #[cfg(feature = "federation-blobs")]
    fn working_dir(&self, _: &SessionKey) -> Result<PathBuf> {
        anyhow::bail!("the receiving session has no working directory")
    }
    /// Queue a turn for the delivery. Idempotent by message ID.
    fn wake(&self, delivery: &Delivery) -> Result<()>;
    fn progress(&self, delivery: &Delivery) -> Result<Progress>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Delivered,
    Dropped,
}

#[derive(Clone, Copy)]
enum Change {
    Queued,
    Settled(Outcome),
}

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    receipt: Receipt,
    delivery: Delivery,
    accepted: Cursor,
    /// The wake was queued at least once. A queued wake that disappears
    /// without reaching the transcript was cancelled by a stop, so it is
    /// dropped, never queued again.
    #[serde(default)]
    queued: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settled: Option<(Cursor, Outcome)>,
}

impl Record {
    fn events(&self) -> impl Iterator<Item = Event> + '_ {
        let message = &self.delivery.message;
        let accepted = Event {
            cursor: self.accepted,
            kind: EventKind::MessageAccepted {
                op: self.receipt.op,
                message: message.clone(),
            },
        };
        let settled = self.settled.map(|(cursor, outcome)| Event {
            cursor,
            kind: match outcome {
                Outcome::Delivered => EventKind::MessageDelivered {
                    message: message.clone(),
                },
                Outcome::Dropped => EventKind::MessageDropped {
                    message: message.clone(),
                },
            },
        });
        std::iter::once(accepted).chain(settled)
    }
}

#[derive(Default)]
struct SenderLog {
    records: BTreeMap<OpId, Record>,
    last: Cursor,
}

pub(super) struct Inbox<W> {
    dir: PathBuf,
    links: PathBuf,
    wakes: W,
    budget: Option<Arc<budget::Budget>>,
    roster: Option<Arc<Roster>>,
    senders: Mutex<HashMap<DaemonId, SenderLog>>,
    events: broadcast::Sender<(DaemonId, Event)>,
}

impl<W: Wakes> Inbox<W> {
    pub(super) fn open(dir: PathBuf, links: PathBuf, wakes: W) -> Result<Self> {
        let mut senders: HashMap<DaemonId, SenderLog> = HashMap::new();
        for (sender, record) in load_records(&dir)? {
            let log = senders.entry(sender).or_default();
            let last = record.settled.map_or(record.accepted, |(cursor, _)| cursor);
            log.last = log.last.max(last);
            log.records.insert(record.receipt.op, record);
        }
        Ok(Self {
            dir,
            links,
            wakes,
            budget: None,
            roster: None,
            senders: Mutex::new(senders),
            events: broadcast::channel(256).0,
        })
    }

    pub(super) fn with_budget(mut self, budget: Arc<budget::Budget>) -> Self {
        self.budget = Some(budget);
        self
    }

    pub(super) fn with_roster(mut self, roster: Arc<Roster>) -> Self {
        self.roster = Some(roster);
        self
    }

    pub(super) fn apply_budget(
        &self,
        sender: DaemonId,
        op: OpId,
        apply: impl FnOnce() -> Reply,
    ) -> Reply {
        // Share the OpId claim lock with message commits, not with blob pulls.
        let senders = self.lock();
        if senders
            .get(&sender)
            .is_some_and(|log| log.records.contains_key(&op))
        {
            return budget::op_conflict();
        }
        if self
            .roster
            .as_ref()
            .is_some_and(|roster| roster.uses_stop_op(sender, op))
        {
            return budget::op_conflict();
        }
        apply()
    }

    pub(super) fn claim_roster_stop(
        &self,
        sender: DaemonId,
        op: OpId,
        apply: impl FnOnce() -> Reply,
    ) -> Reply {
        let senders = self.lock();
        if senders
            .get(&sender)
            .is_some_and(|log| log.records.contains_key(&op))
        {
            return budget::op_conflict();
        }
        if let Some(budget) = &self.budget {
            match budget.receipt(sender, op) {
                Ok(None) => {}
                Ok(Some(_)) => return budget::op_conflict(),
                Err(error) => return budget::unavailable(error),
            }
        }
        apply()
    }

    /// Apply a command from an authenticated sender at most once.
    pub(super) fn command(&self, sender: DaemonId, command: Command) -> Reply {
        let Operation::DirectMessage(message) = &command.body else {
            return Reply::Refused(Refusal::new(
                RefusalKind::Unsupported,
                "required attachments were not prepared",
            ));
        };
        self.commit(
            sender,
            &command,
            message,
            || {
                crate::session::image_catalog::contains_markers(&message.text).then(|| {
                    Reply::Refused(Refusal::new(
                        RefusalKind::Unsupported,
                        "send image markers with their attachments",
                    ))
                })
            },
            |address, _| Ok(presentation::recipient_input(address, message)),
            |_, _| Ok(()),
        )
    }

    #[cfg(feature = "federation-blobs")]
    pub(super) fn preflight(
        &self,
        sender: DaemonId,
        command: &Command,
        message: &DirectMessage,
    ) -> Result<(), Reply> {
        let payload = Self::payload(command)?;
        self.check(
            self.lock().get(&sender),
            sender,
            command.op,
            payload,
            message,
        )?;
        Ok(())
    }

    fn payload(command: &Command) -> Result<Digest, Reply> {
        command.body.digest().map_err(|error| {
            Reply::Refused(Refusal::new(RefusalKind::Unsupported, error.to_string()))
        })
    }

    #[cfg(feature = "federation-blobs")]
    pub(super) fn working_dir(&self, session: &SessionKey) -> Result<PathBuf> {
        self.wakes.working_dir(session)
    }

    pub(super) fn commit(
        &self,
        sender: DaemonId,
        command: &Command,
        message: &DirectMessage,
        commit_refusal: impl Fn() -> Option<Reply>,
        input: impl FnOnce(&RemoteAddress, &MessageId) -> Result<LiveTurnInput>,
        publish: impl FnOnce(&mut LiveTurnInput, &MessageId) -> Result<(), Reply>,
    ) -> Reply {
        let op = command.op;
        let payload = match Self::payload(command) {
            Ok(digest) => digest,
            Err(reply) => return reply,
        };
        let mut senders = self.lock();
        let log = senders.entry(sender).or_default();
        let address = match self.check(Some(log), sender, op, payload, message) {
            Ok(address) => address,
            Err(reply) => return reply,
        };
        if let Some(reply) = commit_refusal() {
            return reply;
        }
        let message_id = MessageId::derive(sender, op);
        let mut input = match input(&address, &message_id) {
            Ok(input) => input,
            Err(error) => {
                crate::logging::warn(&format!("federation input preparation failed: {error:#}"));
                return Reply::Refused(Refusal::new(
                    RefusalKind::Unavailable,
                    "the receiver could not register the attachments",
                ));
            }
        };
        if let Some(reply) = commit_refusal() {
            return reply;
        }
        // After publication starts there is no deadline or link refusal. A
        // failed durable write has an unknown outcome, and retries use this ID.
        if let Err(reply) = publish(&mut input, &message_id) {
            return reply;
        }
        let delivery = Delivery {
            message: message_id,
            session: message.to.clone(),
            input,
        };
        let receipt = Receipt {
            op,
            payload,
            message: delivery.message.clone(),
        };
        let record = Record {
            receipt: receipt.clone(),
            delivery,
            accepted: log.last.next(),
            queued: false,
            settled: None,
        };
        if let Err(error) = self.write(sender, &record) {
            crate::logging::error(&format!("federation inbox commit failed: {error:#}"));
            return Reply::OutcomeUnknown { op };
        }
        log.last = record.accepted;
        // Publish under the lock that allocated the cursor, so live events
        // leave in cursor order.
        self.publish(sender, record.events().next());
        let delivery = record.delivery.clone();
        log.records.insert(op, record);
        drop(senders);
        self.queue(sender, op, &delivery);
        Reply::Receipt(receipt)
    }

    /// Accept a delivery a governance service authorized. It shares the
    /// message, budget and roster operation-ID namespace, then persists the
    /// receipt and queues the wake like any other inbox operation.
    pub(super) fn accept_delivery(
        &self,
        sender: DaemonId,
        op: OpId,
        payload: Digest,
        delivery: impl FnOnce() -> Result<Delivery, Refusal>,
    ) -> Reply {
        let mut senders = self.lock();
        let log = senders.entry(sender).or_default();
        if let Some(record) = log.records.get(&op) {
            return if record.receipt.payload == payload {
                Reply::Receipt(record.receipt.clone())
            } else {
                budget::op_conflict()
            };
        }
        if self
            .roster
            .as_ref()
            .is_some_and(|roster| roster.uses_stop_op(sender, op))
        {
            return budget::op_conflict();
        }
        if let Some(budget) = &self.budget {
            match budget.receipt(sender, op) {
                Ok(None) => {}
                Ok(Some(_)) => return budget::op_conflict(),
                Err(error) => return budget::unavailable(error),
            }
        }
        let delivery = match delivery() {
            Ok(delivery) => delivery,
            Err(refusal) => return Reply::Refused(refusal),
        };
        if !self.wakes.session_exists(&delivery.session) {
            return Reply::Refused(Refusal::new(
                RefusalKind::NotVisible,
                "the recipient session is unavailable",
            ));
        }
        let receipt = Receipt {
            op,
            payload,
            message: delivery.message.clone(),
        };
        let record = Record {
            receipt: receipt.clone(),
            delivery,
            accepted: log.last.next(),
            queued: false,
            settled: None,
        };
        if let Err(error) = self.write(sender, &record) {
            crate::logging::error(&format!("federation inbox commit failed: {error:#}"));
            return Reply::OutcomeUnknown { op };
        }
        log.last = record.accepted;
        self.publish(sender, record.events().next());
        let delivery = record.delivery.clone();
        log.records.insert(op, record);
        drop(senders);
        self.queue(sender, op, &delivery);
        Reply::Receipt(receipt)
    }

    fn check(
        &self,
        log: Option<&SenderLog>,
        sender: DaemonId,
        op: OpId,
        payload: Digest,
        message: &DirectMessage,
    ) -> Result<RemoteAddress, Reply> {
        if let Some(record) = log.and_then(|log| log.records.get(&op)) {
            return Err(if record.receipt.payload == payload {
                Reply::Receipt(record.receipt.clone())
            } else {
                budget::op_conflict()
            });
        }
        if self
            .roster
            .as_ref()
            .is_some_and(|roster| roster.uses_stop_op(sender, op))
        {
            return Err(budget::op_conflict());
        }
        if let Some(budget) = &self.budget {
            match budget.receipt(sender, op) {
                Ok(None) => {}
                Ok(Some(_)) => return Err(budget::op_conflict()),
                Err(error) => return Err(budget::unavailable(error)),
            }
        }
        if let Some(attempt) = message.attempt
            && let Err(refusal) = super::spawn::check_dm_attempt(attempt, &message.to)
        {
            return Err(Reply::Refused(refusal));
        }
        let address = match Links::load(&self.links) {
            Ok(links) => links
                .inbound(sender, &message.from, &message.to)
                .map(|link| link.address.clone()),
            Err(error) => {
                crate::logging::warn(&format!("federation links are unreadable: {error:#}"));
                None
            }
        };
        address
            .filter(|_| self.wakes.session_exists(&message.to))
            .ok_or_else(|| {
                Reply::Refused(Refusal::new(
                    RefusalKind::NotVisible,
                    "no link here pairs that sender with that session",
                ))
            })
    }

    pub(super) fn receipt(&self, sender: DaemonId, op: OpId) -> Reply {
        match self
            .lock()
            .get(&sender)
            .and_then(|log| log.records.get(&op))
        {
            Some(record) => Reply::Receipt(record.receipt.clone()),
            None => Reply::Refused(Refusal::new(
                RefusalKind::UnknownOp,
                "no receipt for that operation",
            )),
        }
    }

    /// Events for `sender` after `after`, and a feed of later ones. The feed
    /// opens first, so an event can appear in both but never in neither.
    pub(super) fn events_after(
        &self,
        sender: DaemonId,
        after: Cursor,
    ) -> (Vec<Event>, broadcast::Receiver<(DaemonId, Event)>) {
        let live = self.events.subscribe();
        let mut replay: Vec<Event> = self
            .lock()
            .get(&sender)
            .into_iter()
            .flat_map(|log| log.records.values())
            .flat_map(Record::events)
            .filter(|event| event.cursor > after)
            .collect();
        replay.sort_by_key(|event| event.cursor);
        (replay, live)
    }

    /// One recovery pass over unsettled records: retire what was delivered or
    /// dropped and queue again any wake that is missing. Returns how many
    /// records are still unsettled.
    pub(super) fn settle(&self) -> usize {
        let pending: Vec<(DaemonId, OpId, Delivery, bool)> = self
            .lock()
            .iter()
            .flat_map(|(sender, log)| {
                log.records
                    .values()
                    .filter(|record| record.settled.is_none())
                    .map(|record| {
                        let op = record.receipt.op;
                        (*sender, op, record.delivery.clone(), record.queued)
                    })
            })
            .collect();
        let mut unsettled = 0;
        for (sender, op, delivery, queued) in pending {
            let outcome = match self.wakes.progress(&delivery) {
                Ok(Progress::Delivered) => Some(Outcome::Delivered),
                Ok(Progress::Gone) => Some(Outcome::Dropped),
                Ok(Progress::Missing) if queued => Some(Outcome::Dropped),
                Ok(Progress::Missing) => {
                    self.queue(sender, op, &delivery);
                    None
                }
                Ok(Progress::Queued) => {
                    if !queued {
                        self.update(sender, op, Change::Queued);
                    }
                    None
                }
                Ok(Progress::Busy) => None,
                Err(error) => {
                    crate::logging::warn(&format!(
                        "federation delivery {} is unknown: {error:#}",
                        delivery.message
                    ));
                    None
                }
            };
            match outcome {
                Some(outcome) if self.retire(sender, op, outcome) => {}
                _ => unsettled += 1,
            }
        }
        unsettled
    }

    /// Queue the wake, then record durably that it was queued.
    fn queue(&self, sender: DaemonId, op: OpId, delivery: &Delivery) {
        match self.wakes.wake(delivery) {
            Ok(()) => {
                self.update(sender, op, Change::Queued);
            }
            Err(error) => crate::logging::warn(&format!(
                "federation wake for {} is retried: {error:#}",
                delivery.message
            )),
        }
    }

    fn retire(&self, sender: DaemonId, op: OpId, outcome: Outcome) -> bool {
        self.update(sender, op, Change::Settled(outcome))
    }

    /// Change one record durably. Settling takes the next cursor and
    /// publishes its event under the lock that allocated it.
    fn update(&self, sender: DaemonId, op: OpId, change: Change) -> bool {
        let mut senders = self.lock();
        let Some(log) = senders.get_mut(&sender) else {
            return false;
        };
        let Some(mut record) = log.records.get(&op).cloned() else {
            return false;
        };
        match change {
            Change::Queued => record.queued = true,
            Change::Settled(_) if record.settled.is_some() => return true,
            Change::Settled(outcome) => record.settled = Some((log.last.next(), outcome)),
        }
        if let Err(error) = self.write(sender, &record) {
            crate::logging::warn(&format!("federation inbox update failed: {error:#}"));
            return false;
        }
        if let Change::Settled(_) = change {
            log.last = log.last.next();
            self.publish(sender, record.events().last());
        }
        log.records.insert(op, record);
        true
    }

    fn publish(&self, sender: DaemonId, event: Option<Event>) {
        let Some(event) = event else {
            return;
        };
        let cursor = event.cursor;
        if self.events.send((sender, event)).is_err() {
            crate::logging::debug(&format!(
                "federation event {cursor:?} for {sender} waits for replay: no peer is subscribed"
            ));
        }
    }

    fn write(&self, sender: DaemonId, record: &Record) -> Result<()> {
        let path = self
            .dir
            .join(sender.to_string())
            .join(format!("{}.json", record.receipt.op));
        crate::storage::write_json_secret(&path, record)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<DaemonId, SenderLog>> {
        self.senders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn load_records(dir: &Path) -> Result<Vec<(DaemonId, Record)>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", dir.display())),
    };
    let mut records = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(Ok(sender)) = name.to_str().map(str::parse::<DaemonId>) else {
            continue;
        };
        for file in fs::read_dir(entry.path())? {
            let path = file?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                let record: Record = crate::storage::read_json(&path)
                    .with_context(|| format!("read {}", path.display()))?;
                records.push((sender, record));
            }
        }
    }
    Ok(records)
}
