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
//! before it, nothing exists and the sender retries the same operation; after
//! it, [`Inbox::settle`] finds the record unsettled and queues the wake again,
//! which is a no-op if the wake is queued or the transcript already holds the
//! input. A settled record is retired with a delivered or dropped event.

use std::{
    collections::{BTreeMap, HashMap},
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::{Context, Result};
use jcode_federation_types::{
    Command, Cursor, DaemonId, Event, EventKind, MessageId, OpId, Operation, Receipt, Refusal,
    RefusalKind, Reply, SessionKey,
};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use super::{Links, presentation};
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
    /// The session stopped. Its queued wakes were discarded.
    Stopped,
    /// Neither queued nor delivered: the wake was never queued or was lost.
    Missing,
}

/// The session runtime, kept behind a trait so the commit and recovery rules
/// can be tested without one.
pub(super) trait Wakes: Send + Sync + 'static {
    fn session_exists(&self, session: &SessionKey) -> bool;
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

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    receipt: Receipt,
    delivery: Delivery,
    accepted: Cursor,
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
            senders: Mutex::new(senders),
            events: broadcast::channel(256).0,
        })
    }

    /// Apply a command from an authenticated sender at most once.
    pub(super) fn command(&self, sender: DaemonId, command: Command) -> Reply {
        let Command { op, body } = command;
        let payload = body.digest();
        let Operation::DirectMessage(message) = body;
        let mut senders = self.lock();
        let log = senders.entry(sender).or_default();
        if let Some(record) = log.records.get(&op) {
            return if record.receipt.payload == payload {
                Reply::Receipt(record.receipt.clone())
            } else {
                Reply::Refused(Refusal::new(
                    RefusalKind::OpConflict,
                    "this operation ID was used with a different payload",
                ))
            };
        }
        let link = match Links::load(&self.links) {
            Ok(links) => links
                .inbound(sender, &message.from, &message.to)
                .map(|link| link.address.clone()),
            Err(error) => {
                crate::logging::warn(&format!("federation links are unreadable: {error:#}"));
                None
            }
        };
        let Some(address) = link.filter(|_| self.wakes.session_exists(&message.to)) else {
            return Reply::Refused(Refusal::new(
                RefusalKind::NotVisible,
                "no link here pairs that sender with that session",
            ));
        };
        let delivery = Delivery {
            message: MessageId::derive(sender, op),
            session: message.to.clone(),
            input: presentation::recipient_input(&address, &message),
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
            settled: None,
        };
        if let Err(error) = self.write(sender, &record) {
            crate::logging::error(&format!("federation inbox commit failed: {error:#}"));
            return Reply::Refused(Refusal::new(
                RefusalKind::Unavailable,
                "the receiver could not store the message",
            ));
        }
        log.last = record.accepted;
        let event = record.events().next();
        let delivery = record.delivery.clone();
        log.records.insert(op, record);
        drop(senders);
        if let Some(event) = event {
            let _ = self.events.send((sender, event));
        }
        if let Err(error) = self.wakes.wake(&delivery) {
            crate::logging::warn(&format!(
                "federation wake for {} is retried: {error:#}",
                delivery.message
            ));
        }
        Reply::Receipt(receipt)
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
        let pending: Vec<(DaemonId, OpId, Delivery)> = self
            .lock()
            .iter()
            .flat_map(|(sender, log)| {
                log.records
                    .values()
                    .filter(|record| record.settled.is_none())
                    .map(|record| (*sender, record.receipt.op, record.delivery.clone()))
            })
            .collect();
        let mut unsettled = 0;
        for (sender, op, delivery) in pending {
            let outcome = match self.wakes.progress(&delivery) {
                Ok(Progress::Delivered) => Some(Outcome::Delivered),
                Ok(Progress::Stopped) => Some(Outcome::Dropped),
                Ok(Progress::Queued) => None,
                Ok(Progress::Missing) => {
                    if let Err(error) = self.wakes.wake(&delivery) {
                        crate::logging::warn(&format!(
                            "federation wake for {} failed again: {error:#}",
                            delivery.message
                        ));
                    }
                    None
                }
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

    fn retire(&self, sender: DaemonId, op: OpId, outcome: Outcome) -> bool {
        let mut senders = self.lock();
        let Some(log) = senders.get_mut(&sender) else {
            return false;
        };
        let cursor = log.last.next();
        let Some(record) = log.records.get(&op) else {
            return false;
        };
        let mut settled = record.clone();
        settled.settled = Some((cursor, outcome));
        if let Err(error) = self.write(sender, &settled) {
            crate::logging::warn(&format!("federation inbox retire failed: {error:#}"));
            return false;
        }
        log.last = cursor;
        let event = settled.events().last();
        log.records.insert(op, settled);
        drop(senders);
        if let Some(event) = event {
            let _ = self.events.send((sender, event));
        }
        true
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
        let Some(sender) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<DaemonId>().ok())
        else {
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
