//! Durable per-seat transcript journal written by the turn loop.
//!
//! The governance subscription used to reconstruct turns from stored session
//! files. Now the agent of an observed seat emits each fact when it becomes
//! true: prompts, assistant messages and tool results when the session stores
//! them, and the turn outcome, error, usage and model at the turn exit. The
//! registry is keyed by session id and lives in memory; a session outside it
//! pays one lookup. The journal keeps one append-only file per swarm with a
//! durable per-seat position, bounded retention and a gap marker, and delivery
//! wakes on an append instead of polling.

#[path = "transcript_files.rs"]
mod files;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock, Weak,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::{Context, Result};
use jcode_federation_types::{
    OpId,
    governance::{Position, ReplayItem, SeatId, SwarmId, TurnStop},
};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::{
    message::{ContentBlock, Role},
    session::{Session, StoredDisplayRole, StoredMessage},
};

/// One text-bearing field of an item is capped at this many UTF-8 bytes.
pub(super) const MAX_TEXT_BYTES: usize = 16 * 1024;
/// Retained journal items per swarm. Older positions become a gap.
const MAX_RETAINED_ITEMS: usize = 4096;
/// Rewrite the journal file after this many retention trims, so reaching the
/// cap does not serialize the whole retained range on every appended record.
const REWRITE_BATCH: usize = 256;
/// Most transcript items written to one connection before yielding.
pub(super) const DELIVERY_BATCH: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct TranscriptItem {
    seat: SeatId,
    position: Position,
    content: TranscriptContent,
}

/// The transcript item kinds. Every item is built with its seat and durable
/// position, so neither can be omitted.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum TranscriptContent {
    Prompt {
        text: String,
        display_role: Option<String>,
        truncated: bool,
    },
    Message {
        text: String,
        truncated: bool,
    },
    ToolCall {
        call_id: String,
        name: String,
        output: String,
        is_error: bool,
        truncated: bool,
    },
    TurnEnd {
        stop_reason: TurnStop,
    },
    TurnError {
        message: String,
        truncated: bool,
    },
    Usage {
        model: Option<String>,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: Option<u64>,
        cache_creation_tokens: Option<u64>,
    },
    Gap {
        resume_after: Position,
    },
}

impl TranscriptItem {
    /// The wire form. Transcript items never carry a status `cursor`.
    pub(super) fn replay(&self) -> ReplayItem {
        let seat = self.seat;
        let position = self.position;
        match &self.content {
            TranscriptContent::Prompt {
                text,
                display_role,
                truncated,
            } => ReplayItem::TranscriptPrompt {
                seat,
                position,
                text: text.clone(),
                display_role: display_role.clone(),
                truncated: *truncated,
            },
            TranscriptContent::Message { text, truncated } => ReplayItem::TranscriptMessage {
                seat,
                position,
                text: text.clone(),
                truncated: *truncated,
            },
            TranscriptContent::ToolCall {
                call_id,
                name,
                output,
                is_error,
                truncated,
            } => ReplayItem::TranscriptToolCall {
                seat,
                position,
                call_id: call_id.clone(),
                name: name.clone(),
                output: output.clone(),
                is_error: *is_error,
                truncated: *truncated,
            },
            TranscriptContent::TurnEnd { stop_reason } => ReplayItem::TranscriptTurnEnd {
                seat,
                position,
                stop_reason: stop_reason.clone(),
            },
            TranscriptContent::TurnError { message, truncated } => {
                ReplayItem::TranscriptTurnError {
                    seat,
                    position,
                    message: message.clone(),
                    truncated: *truncated,
                }
            }
            TranscriptContent::Usage {
                model,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_creation_tokens,
            } => ReplayItem::TranscriptUsage {
                seat,
                position,
                model: model.clone(),
                input_tokens: *input_tokens,
                output_tokens: *output_tokens,
                cache_read_tokens: *cache_read_tokens,
                cache_creation_tokens: *cache_creation_tokens,
            },
            TranscriptContent::Gap { resume_after } => ReplayItem::TranscriptGap {
                seat,
                resume_after: *resume_after,
            },
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct JournalLine {
    source: String,
    item: TranscriptItem,
}

/// Durable progress of one seat in a swarm journal. `emitted` is the highest
/// assigned position and `evicted` the last position dropped by retention.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LostRange {
    from: u64,
    through: u64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct SeatFloor {
    #[serde(default)]
    emitted: u64,
    #[serde(default)]
    evicted: u64,
    /// Positions that were emitted before a crash but no longer exist in the
    /// journal. A subscriber resuming before one receives a gap through the
    /// end of the range.
    #[serde(default)]
    lost: Vec<LostRange>,
    /// A previous append failed; the next successful append writes a gap
    /// item first so the subscriber knows records are missing.
    #[serde(default)]
    gap_pending: bool,
}

impl SeatFloor {
    fn record_lost(&mut self, from: u64, through: u64) {
        let from = from.max(self.evicted.saturating_add(1)).max(1);
        if from > through {
            return;
        }
        self.lost.push(LostRange { from, through });
        self.lost.sort_unstable_by_key(|range| range.from);
        let mut merged: Vec<LostRange> = Vec::with_capacity(self.lost.len());
        for range in self.lost.drain(..) {
            match merged.last_mut() {
                Some(last) if range.from <= last.through.saturating_add(1) => {
                    last.through = last.through.max(range.through);
                }
                _ => merged.push(range),
            }
        }
        self.lost = merged;
    }
}

pub(super) struct Transcript {
    root: PathBuf,
    journals: Mutex<HashMap<SwarmId, SwarmJournal>>,
    notify: broadcast::Sender<()>,
}

#[derive(Default)]
struct SwarmJournal {
    floors: BTreeMap<String, SeatFloor>,
    entries: Vec<JournalLine>,
    loaded: bool,
    rewrite_pending: usize,
}

#[derive(Clone, Default)]
struct UsageAccum {
    input: u64,
    output: u64,
    cache_read: Option<u64>,
    cache_creation: Option<u64>,
    any: bool,
}

impl UsageAccum {
    fn add(&mut self, usage: &crate::session::StoredTokenUsage) {
        self.any = true;
        self.input = self.input.saturating_add(usage.input_tokens);
        self.output = self.output.saturating_add(usage.output_tokens);
        add_optional(&mut self.cache_read, usage.cache_read_input_tokens);
        add_optional(&mut self.cache_creation, usage.cache_creation_input_tokens);
    }
}

fn add_optional(total: &mut Option<u64>, value: Option<u64>) {
    if let Some(value) = value {
        *total = Some(total.unwrap_or(0).saturating_add(value));
    }
}

/// Per-turn writer state held in the observed-seat registry. `message_id` is
/// the first observed stored message of the turn, giving turn-level records a
/// source-derived identity. Usage accumulates only from facts emitted while
/// the seat was observed.
struct TurnWriter {
    message_id: String,
    usage: UsageAccum,
    /// A turn that was already running when the seat became observed reports
    /// no usage item, because its earlier tokens were never emitted.
    suppress_usage: bool,
    seen: HashSet<String>,
}

struct ObservedSeat {
    swarm: SwarmId,
    native: String,
    seat: SeatId,
    active: bool,
    transcript: Weak<Transcript>,
    turn: Option<TurnWriter>,
    activated_mid_turn: bool,
}

struct Observed {
    seats: HashMap<String, ObservedSeat>,
}

static OBSERVED: OnceLock<Mutex<Observed>> = OnceLock::new();
/// Active observed seats, checked before taking any lock on the hot path.
static OBSERVED_ACTIVE: AtomicUsize = AtomicUsize::new(0);

fn observed() -> &'static Mutex<Observed> {
    OBSERVED.get_or_init(|| {
        Mutex::new(Observed {
            seats: HashMap::new(),
        })
    })
}

fn observed_lock() -> std::sync::MutexGuard<'static, Observed> {
    observed()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
pub(super) fn session_observed(session: &str) -> bool {
    observed_lock()
        .seats
        .get(session)
        .is_some_and(|entry| entry.active)
}

#[cfg(test)]
pub(super) fn reset_for_test() {
    let mut guard = observed_lock();
    guard.seats.clear();
    OBSERVED_ACTIVE.store(0, Ordering::Release);
}

#[cfg(test)]
pub(super) fn observe_test_seat(session: &str) {
    let mut guard = observed_lock();
    let inserted = guard
        .seats
        .insert(
            session.to_owned(),
            ObservedSeat {
                swarm: SwarmId(OpId::from_bytes([0; 16])),
                native: "native".to_owned(),
                seat: SeatId(OpId::from_bytes([0; 16])),
                active: true,
                transcript: Weak::new(),
                turn: None,
                activated_mid_turn: false,
            },
        )
        .is_none();
    if inserted {
        OBSERVED_ACTIVE.fetch_add(1, Ordering::AcqRel);
    }
}

fn set_active(entry: &mut ObservedSeat, active: bool) {
    let before = entry.active || entry.turn.is_some();
    entry.active = active;
    let after = entry.active || entry.turn.is_some();
    match (before, after) {
        (false, true) => {
            OBSERVED_ACTIVE.fetch_add(1, Ordering::AcqRel);
        }
        (true, false) => {
            OBSERVED_ACTIVE.fetch_sub(1, Ordering::AcqRel);
        }
        _ => {}
    }
}

/// Record the currently bound seats of one swarm and native target. New seats
/// start observing now; seats no longer present are marked inactive.
pub(super) fn observe_seats(
    transcript: &std::sync::Arc<Transcript>,
    swarm: SwarmId,
    native: &str,
    seats: &[(SeatId, String)],
) {
    let mut guard = observed_lock();
    let obs = &mut *guard;
    let current: HashSet<&str> = seats.iter().map(|(_, session)| session.as_str()).collect();
    for (seat, session) in seats {
        match obs.seats.get_mut(session) {
            Some(entry) if entry.swarm == swarm && entry.native == native => {
                let before = entry.active || entry.turn.is_some();
                entry.seat = *seat;
                let next = std::sync::Arc::downgrade(transcript);
                if !Weak::ptr_eq(&entry.transcript, &next) {
                    entry.turn = None;
                }
                entry.transcript = next;
                if !entry.active {
                    entry.activated_mid_turn =
                        crate::turn_cancel_registry::has_active_turn(session);
                }
                entry.active = true;
                if !before {
                    OBSERVED_ACTIVE.fetch_add(1, Ordering::AcqRel);
                }
            }
            _ => {
                if let Some(previous) = obs.seats.get(session)
                    && (previous.active || previous.turn.is_some())
                {
                    OBSERVED_ACTIVE.fetch_sub(1, Ordering::AcqRel);
                }
                obs.seats.insert(
                    session.clone(),
                    ObservedSeat {
                        swarm,
                        native: native.to_owned(),
                        seat: *seat,
                        active: true,
                        transcript: std::sync::Arc::downgrade(transcript),
                        turn: None,
                        activated_mid_turn: crate::turn_cancel_registry::has_active_turn(session),
                    },
                );
                OBSERVED_ACTIVE.fetch_add(1, Ordering::AcqRel);
            }
        }
    }
    for (session, entry) in &mut obs.seats {
        if entry.swarm == swarm && entry.native == native && !current.contains(session.as_str()) {
            set_active(entry, false);
        }
    }
}

/// A seat left its native swarm: no later fact is emitted until it rejoins.
pub(crate) fn member_left(native: &str, session: &str) {
    let mut guard = observed_lock();
    if let Some(entry) = guard.seats.get_mut(session)
        && entry.native == native
    {
        set_active(entry, false);
    }
}

/// A previously observed seat rejoined its native swarm. Emission continues
/// with new facts only, under a fresh turn writer.
pub(crate) fn member_joined(native: &str, session: &str) {
    let mut guard = observed_lock();
    if let Some(entry) = guard.seats.get_mut(session)
        && entry.native == native
        && !entry.active
    {
        entry.activated_mid_turn = crate::turn_cancel_registry::has_active_turn(session);
        set_active(entry, true);
    }
}

/// Cheap observation check for the turn exits: one atomic load, then a map
/// lookup only when at least one seat is observed.
pub(crate) fn observes(session_id: &str) -> bool {
    if OBSERVED_ACTIVE.load(Ordering::Acquire) == 0 {
        return false;
    }
    observed_lock()
        .seats
        .get(session_id)
        .is_some_and(|entry| entry.active || entry.turn.is_some())
}

/// Emit the record(s) of a message the agent has just stored for a turn.
/// Non-observed sessions return after one registry lookup.
pub(crate) fn message_stored(session: &Session) {
    stored(session, true);
}

/// Emit the record(s) of a message inserted outside the add funnel
/// (repaired interrupted tool results). It never opens or advances a turn.
pub(crate) fn inserted_message_stored(session: &Session, message: &StoredMessage) {
    if OBSERVED_ACTIVE.load(Ordering::Acquire) == 0 {
        return;
    }
    let (transcript, swarm, seat) = {
        let guard = observed_lock();
        let Some(entry) = guard.seats.get(session.id()) else {
            return;
        };
        if !entry.active && entry.turn.is_none() {
            return;
        }
        let Some(transcript) = entry.transcript.upgrade() else {
            return;
        };
        (transcript, entry.swarm, entry.seat)
    };
    let candidates = message_candidates(session, message);
    if candidates.is_empty() {
        return;
    }
    if let Err(error) = transcript.emit_batch(swarm, seat, candidates) {
        crate::logging::warn(&format!(
            "governance transcript emit failed for {}: {error:#}",
            session.id()
        ));
    }
}

/// A context-only record (a client-opened ask answered while idle) is stored
/// without a turn: emit its record but never open or feed a turn writer.
pub(crate) fn context_stored(session: &Session) {
    stored(session, false);
}

fn stored(session: &Session, turn_message: bool) {
    if OBSERVED_ACTIVE.load(Ordering::Acquire) == 0 {
        return;
    }
    let (transcript, swarm, seat) = {
        let guard = observed_lock();
        let Some(entry) = guard.seats.get(session.id()) else {
            return;
        };
        if !entry.active && entry.turn.is_none() {
            return;
        }
        let Some(transcript) = entry.transcript.upgrade() else {
            return;
        };
        (transcript, entry.swarm, entry.seat)
    };
    let Some(message) = session.last_message() else {
        return;
    };
    let candidates = message_candidates(session, message);
    let assistant_usage = if message.role == Role::Assistant {
        message.token_usage.as_ref()
    } else {
        None
    };
    let starts_turn = turn_message
        && message.role == Role::User
        && !message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolResult { .. }));
    if candidates.is_empty() && assistant_usage.is_none() && !starts_turn {
        return;
    }
    if !candidates.is_empty() {
        match transcript.emit_batch(swarm, seat, candidates) {
            Ok(_) => {}
            Err(error) => {
                crate::logging::warn(&format!(
                    "governance transcript emit failed for {}: {error:#}",
                    session.id()
                ));
                return;
            }
        }
    }
    if !turn_message {
        return;
    }
    let mut guard = observed_lock();
    let Some(entry) = guard.seats.get_mut(session.id()) else {
        return;
    };
    if entry.seat != seat || entry.swarm != swarm {
        return;
    }
    if !entry.active && entry.turn.is_none() {
        return;
    }
    let next = std::sync::Arc::downgrade(&transcript);
    if !Weak::ptr_eq(&entry.transcript, &next) {
        return;
    }
    let suppress_usage = entry.activated_mid_turn || !starts_turn;
    entry.activated_mid_turn = false;
    let turn = entry.turn.get_or_insert_with(|| TurnWriter {
        message_id: message.id.clone(),
        usage: UsageAccum::default(),
        suppress_usage,
        seen: HashSet::new(),
    });
    if let Some(usage) = assistant_usage
        && turn.seen.insert(message.id.clone())
    {
        turn.usage.add(usage);
    }
}

/// What the turn exit knows about the outcome.
pub(crate) enum TurnOutcome {
    Completed,
    Interrupted,
    Suspended,
    Failed(String),
}

/// Emit the turn-level records at the exit that knows the outcome.
/// A suspended reload turn writes no end record and keeps its writer state
/// so the resumed exit closes the same turn.
pub(crate) fn turn_finished(session: &Session, outcome: TurnOutcome, model: Option<String>) {
    if matches!(outcome, TurnOutcome::Suspended) {
        return;
    }
    if OBSERVED_ACTIVE.load(Ordering::Acquire) == 0 {
        return;
    }
    let (transcript, swarm, seat, turn, attempt_id) = {
        let mut guard = observed_lock();
        let Some(entry) = guard.seats.get_mut(session.id()) else {
            return;
        };
        if !entry.active && entry.turn.is_none() {
            return;
        }
        let Some(transcript) = entry.transcript.upgrade() else {
            return;
        };
        let turn = entry.turn.take();
        entry.activated_mid_turn = false;
        if !entry.active && turn.is_some() {
            OBSERVED_ACTIVE.fetch_sub(1, Ordering::AcqRel);
        }
        let attempt_id = turn
            .is_none()
            .then(|| chrono::Utc::now().timestamp_micros().to_string());
        (transcript, entry.swarm, entry.seat, turn, attempt_id)
    };
    let turn = turn.unwrap_or_else(|| TurnWriter {
        message_id: format!("attempt-{}", attempt_id.as_deref().unwrap_or("")),
        usage: UsageAccum::default(),
        suppress_usage: true,
        seen: HashSet::new(),
    });
    let id = turn.message_id;
    let mut batch = Vec::new();
    match outcome {
        TurnOutcome::Completed => batch.push((
            format!("m:{id}:turn_end"),
            TranscriptContent::TurnEnd {
                stop_reason: TurnStop::Completed,
            },
        )),
        TurnOutcome::Interrupted => batch.push((
            format!("m:{id}:turn_end"),
            TranscriptContent::TurnEnd {
                stop_reason: TurnStop::Interrupted,
            },
        )),
        TurnOutcome::Failed(message) => {
            let (message, truncated) = cap_text(&message);
            batch.push((
                format!("m:{id}:error"),
                TranscriptContent::TurnError { message, truncated },
            ));
            batch.push((
                format!("m:{id}:turn_end"),
                TranscriptContent::TurnEnd {
                    stop_reason: TurnStop::Failed,
                },
            ));
        }
        TurnOutcome::Suspended => unreachable!(),
    }
    if turn.usage.any && !turn.suppress_usage {
        batch.push((
            format!("m:{id}:usage"),
            TranscriptContent::Usage {
                model,
                input_tokens: turn.usage.input,
                output_tokens: turn.usage.output,
                cache_read_tokens: turn.usage.cache_read,
                cache_creation_tokens: turn.usage.cache_creation,
            },
        ));
    }
    if let Err(error) = transcript.emit_batch(swarm, seat, batch) {
        crate::logging::warn(&format!(
            "governance transcript turn exit emit failed for {}: {error:#}",
            session.id()
        ));
    }
}

fn message_candidates(
    session: &Session,
    message: &StoredMessage,
) -> Vec<(String, TranscriptContent)> {
    let mut out = Vec::new();
    match message.role {
        Role::User => {
            let mut has_results = false;
            for (block_index, block) in message.content.iter().enumerate() {
                let ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } = block
                else {
                    continue;
                };
                has_results = true;
                let name = tool_name(session, tool_use_id).unwrap_or_else(|| "unknown".to_owned());
                let (output, truncated) = cap_text(content);
                out.push((
                    format!("m:{}:tool:{block_index}:{tool_use_id}", message.id),
                    TranscriptContent::ToolCall {
                        call_id: tool_use_id.clone(),
                        name,
                        output,
                        is_error: is_error.unwrap_or(false),
                        truncated,
                    },
                ));
            }
            if has_results {
                if let Some(candidate) = shown_user_response_candidate(session, &message.id) {
                    out.push(candidate);
                }
                return out;
            }
            if message.display_role == Some(StoredDisplayRole::InterruptionNotice) {
                return out;
            }
            let text = join_text(&message.content);
            if text.trim().is_empty() {
                return out;
            }
            let (text, truncated) = cap_text(&text);
            out.push((
                format!("m:{}:prompt", message.id),
                TranscriptContent::Prompt {
                    text,
                    display_role: message.display_role.map(StoredDisplayRole::wire_name),
                    truncated,
                },
            ));
        }
        Role::Assistant => {
            let text = join_text(&message.content);
            if !text.trim().is_empty() {
                let (text, truncated) = cap_text(&text);
                out.push((
                    format!("m:{}:text", message.id),
                    TranscriptContent::Message { text, truncated },
                ));
            }
        }
    }
    out
}

/// A turn that answered through a lone shown `user_response` has no closing
/// assistant text. Emit the Markdown the user saw as the assistant message,
/// once the receipt message is stored.
fn shown_user_response_candidate(
    session: &Session,
    receipt_id: &str,
) -> Option<(String, TranscriptContent)> {
    let messages = session.iter_messages();
    let messages = messages.as_slice();
    let answer = jcode_session_types::assistant_text::shown_user_response(messages)?;
    let index = messages
        .iter()
        .rposition(|message| message.role == Role::Assistant)?;
    let assistant = messages.get(index)?;
    if messages.get(index + 1)?.id != receipt_id {
        return None;
    }
    let (text, truncated) = cap_text(answer);
    Some((
        format!("m:{}:shown", assistant.id),
        TranscriptContent::Message { text, truncated },
    ))
}

fn tool_name(session: &Session, tool_use_id: &str) -> Option<String> {
    for message in session.iter_messages().rev() {
        for block in message.content.iter().rev() {
            if let ContentBlock::ToolUse { id, name, .. } = block
                && id == tool_use_id
            {
                return Some(name.clone());
            }
        }
    }
    None
}

fn join_text(blocks: &[ContentBlock]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        if let ContentBlock::Text { text, .. } = block {
            parts.push(text.as_str());
        }
    }
    parts.join("\n")
}

/// Cut on a char boundary and mark the item truncated.
pub(super) fn cap_text(text: &str) -> (String, bool) {
    if text.len() <= MAX_TEXT_BYTES {
        return (text.to_owned(), false);
    }
    let mut end = MAX_TEXT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

fn seat_key(seat: SeatId) -> String {
    seat.0.to_string()
}

impl Transcript {
    pub(super) fn open(dir: &Path) -> Result<Self> {
        let root = dir.join("transcript");
        std::fs::create_dir_all(&root).with_context(|| format!("create {}", root.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))
                .with_context(|| format!("secure {}", root.display()))?;
        }
        let (notify, _) = broadcast::channel(64);
        Ok(Self {
            root,
            journals: Mutex::new(HashMap::new()),
            notify,
        })
    }

    pub(super) fn subscribe(&self) -> broadcast::Receiver<()> {
        self.notify.subscribe()
    }

    fn journal_path(&self, swarm: SwarmId) -> PathBuf {
        self.root.join(format!("{}.jsonl", swarm.0))
    }

    fn state_path(&self, swarm: SwarmId) -> PathBuf {
        self.root.join(format!("{}.state.json", swarm.0))
    }

    fn load(&self, swarm: SwarmId, journal: &mut SwarmJournal) -> Result<()> {
        let state_path = self.state_path(swarm);
        match std::fs::read(&state_path) {
            Ok(bytes) => {
                journal.floors = serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse {}", state_path.display()))?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("read {}", state_path.display()));
            }
        }
        journal.entries.clear();
        let path = self.journal_path(swarm);
        let data = match std::fs::read(&path) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        let valid = match data.iter().rposition(|byte| *byte == b'\n') {
            Some(index) => index + 1,
            None => 0,
        };
        if valid < data.len() {
            files::truncate_to(&path, valid as u64)?;
        }
        let mut first_position: HashMap<SeatId, u64> = HashMap::new();
        let mut last_position: HashMap<SeatId, u64> = HashMap::new();
        for line in data[..valid].split(|byte| *byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let parsed: JournalLine = serde_json::from_slice(line)
                .with_context(|| format!("parse transcript journal {}", path.display()))?;
            let seat = parsed.item.seat;
            let position = parsed.item.position.0;
            first_position
                .entry(seat)
                .and_modify(|first| *first = (*first).min(position))
                .or_insert(position);
            last_position
                .entry(seat)
                .and_modify(|last| *last = (*last).max(position))
                .or_insert(position);
            journal.entries.push(parsed);
        }
        let mut dirty = false;
        for (seat, last) in last_position {
            let first = first_position.get(&seat).copied().unwrap_or(last);
            let floor = journal.floors.entry(seat_key(seat)).or_default();
            let saved_emitted = floor.emitted;
            let saved_evicted = floor.evicted;
            let saved_lost = floor.lost.clone();
            // The saved checkpoint is durable. If the journal lost a tail, the
            // missing positions stay claimed so new records continue after
            // them and a subscriber resuming earlier receives a gap.
            floor.emitted = saved_emitted.max(last);
            floor.evicted = floor.evicted.max(first.saturating_sub(1));
            if saved_emitted > last {
                floor.record_lost(last.saturating_add(1), saved_emitted);
            }
            if floor.emitted != saved_emitted
                || floor.evicted != saved_evicted
                || floor.lost != saved_lost
            {
                dirty = true;
            }
            let expected_gap = saved_emitted.saturating_add(1);
            if floor.gap_pending
                && journal.entries.iter().any(|line| {
                    line.item.seat == seat
                        && line.item.position.0 == expected_gap
                        && matches!(line.item.content, TranscriptContent::Gap { .. })
                })
            {
                floor.gap_pending = false;
            }
        }
        let seat_keys: Vec<(String, SeatId)> = journal
            .floors
            .keys()
            .filter_map(|key| match key.parse::<OpId>() {
                Ok(op) => Some((key.clone(), SeatId(op))),
                Err(_) => None,
            })
            .collect();
        for (key, seat) in seat_keys {
            if !first_position.contains_key(&seat)
                && let Some(floor) = journal.floors.get_mut(&key)
            {
                let saved_lost = floor.lost.clone();
                let from = floor.evicted.saturating_add(1);
                let emitted = floor.emitted;
                floor.record_lost(from, emitted);
                if floor.lost != saved_lost {
                    dirty = true;
                }
            }
        }
        let trimmed = files::trim(&mut journal.entries, &mut journal.floors);
        if trimmed {
            files::rewrite(&path, &journal.entries)?;
            journal.rewrite_pending = 0;
        }
        if trimmed || dirty {
            crate::storage::write_json_secret_cache(&state_path, &journal.floors)?;
        }
        journal.loaded = true;
        Ok(())
    }

    /// Append the new records of one stored message or one turn exit. A source
    /// already in the journal is skipped, so a repeated fact never gets a
    /// second position.
    fn emit_batch(
        &self,
        swarm: SwarmId,
        seat: SeatId,
        batch: Vec<(String, TranscriptContent)>,
    ) -> Result<usize> {
        let mut journals = self
            .journals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let journal = journals.entry(swarm).or_default();
        if !journal.loaded {
            self.load(swarm, journal)?;
        }
        let key = seat_key(seat);
        let mut floor = match journal.floors.get(&key) {
            Some(floor) => floor.clone(),
            None => SeatFloor::default(),
        };
        let mut position_cursor = floor.emitted;
        let mut new_lines = Vec::new();
        if floor.gap_pending {
            let gap_position = Position(position_cursor.saturating_add(1).max(1));
            position_cursor = gap_position.0;
            new_lines.push(JournalLine {
                source: format!("gap:{}", gap_position.0),
                item: TranscriptItem {
                    seat,
                    position: gap_position,
                    content: TranscriptContent::Gap {
                        resume_after: gap_position,
                    },
                },
            });
        }
        let mut records = 0usize;
        for (source, content) in batch {
            if journal
                .entries
                .iter()
                .any(|line| line.item.seat == seat && line.source == source)
                || new_lines
                    .iter()
                    .any(|line: &JournalLine| line.source == source)
            {
                continue;
            }
            let position = Position(position_cursor.saturating_add(1).max(1));
            position_cursor = position.0;
            records += 1;
            new_lines.push(JournalLine {
                source,
                item: TranscriptItem {
                    seat,
                    position,
                    content,
                },
            });
        }
        if records == 0 && !floor.gap_pending {
            return Ok(0);
        }
        if records == 0 {
            return Ok(0);
        }
        let path = self.journal_path(swarm);
        let appended = records;
        if let Err(error) = files::append(&path, &new_lines) {
            crate::logging::warn(&format!(
                "governance transcript append failed, leaving gap: {error:#}"
            ));
            floor.gap_pending = true;
            journal.floors.insert(key.clone(), floor);
            if let Err(state_error) =
                crate::storage::write_json_secret_cache(&self.state_path(swarm), &journal.floors)
            {
                crate::logging::warn(&format!(
                    "governance transcript state write failed: {state_error:#}"
                ));
            }
            return Ok(appended);
        }
        floor.emitted = position_cursor;
        floor.gap_pending = false;
        journal.entries.extend(new_lines);
        journal.floors.insert(key, floor);
        if files::trim(&mut journal.entries, &mut journal.floors) {
            journal.rewrite_pending = journal.rewrite_pending.saturating_add(1);
            if journal.rewrite_pending >= REWRITE_BATCH {
                files::rewrite(&path, &journal.entries)?;
                journal.rewrite_pending = 0;
            }
        }
        crate::storage::write_json_secret_cache(&self.state_path(swarm), &journal.floors)?;
        if self.notify.send(()).is_err() {
            crate::logging::debug("governance transcript notify had no receiver");
        }
        Ok(appended)
    }

    /// Emit at most `limit` items after the client's per-seat positions.
    /// A position before the retained range or ahead of what was emitted
    /// receives a gap naming where the retained range resumes.
    pub(super) fn deliver(
        &self,
        swarm: SwarmId,
        positions: &mut HashMap<SeatId, Position>,
        limit: usize,
    ) -> Vec<ReplayItem> {
        let mut journals = self
            .journals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let journal = journals.entry(swarm).or_default();
        if !journal.loaded
            && let Err(error) = self.load(swarm, journal)
        {
            crate::logging::warn(&format!(
                "governance transcript journal load failed: {error:#}"
            ));
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut known: Vec<(SeatId, Position)> = Vec::new();
        let mut lost: HashMap<SeatId, Vec<LostRange>> = HashMap::new();
        let mut emitted: Vec<(SeatId, u64)> = Vec::new();
        for (key, floor) in &journal.floors {
            match key.parse::<OpId>() {
                Ok(op) => {
                    let seat = SeatId(op);
                    known.push((seat, Position(floor.evicted)));
                    emitted.push((seat, floor.emitted));
                    if !floor.lost.is_empty() {
                        lost.insert(seat, floor.lost.clone());
                    }
                }
                Err(error) => crate::logging::debug(&format!(
                    "governance transcript state key {key} is not a seat id: {error}"
                )),
            }
        }
        known.sort_unstable_by_key(|(seat, _)| *seat);
        for (seat, evicted) in known {
            let Some(floor) = journal.floors.get(&seat_key(seat)) else {
                continue;
            };
            let after = positions.get(&seat).copied().unwrap_or(Position(0));
            if after.0 < evicted.0 || after.0 > floor.emitted {
                out.push(
                    TranscriptItem {
                        seat,
                        position: Position(0),
                        content: TranscriptContent::Gap {
                            resume_after: evicted,
                        },
                    }
                    .replay(),
                );
                positions.insert(seat, evicted);
                if out.len() >= limit {
                    return out;
                }
            }
        }
        for entry in &journal.entries {
            if out.len() >= limit {
                return out;
            }
            let item = &entry.item;
            if let Some(ranges) = lost.get(&item.seat) {
                emit_lost_ranges(
                    item.seat,
                    ranges,
                    Some(item.position.0),
                    positions,
                    &mut out,
                    limit,
                );
                if out.len() >= limit {
                    return out;
                }
            }
            let after = positions.get(&item.seat).copied().unwrap_or(Position(0));
            if item.position <= after {
                continue;
            }
            out.push(item.replay());
            positions.insert(item.seat, item.position);
        }
        emitted.sort_unstable_by_key(|(seat, _)| *seat);
        for (seat, through) in emitted {
            let ranges = lost.get(&seat).map(Vec::as_slice).unwrap_or(&[]);
            emit_lost_ranges(seat, ranges, None, positions, &mut out, limit);
            if out.len() >= limit {
                return out;
            }
            let after = positions.get(&seat).copied().unwrap_or(Position(0));
            if after.0 < through {
                out.push(
                    TranscriptItem {
                        seat,
                        position: Position(0),
                        content: TranscriptContent::Gap {
                            resume_after: Position(through),
                        },
                    }
                    .replay(),
                );
                positions.insert(seat, Position(through));
                if out.len() >= limit {
                    return out;
                }
            }
        }
        out
    }
}

/// Emit gaps for lost ranges a subscriber has not passed yet. With a `bound`
/// only ranges before that entry position are emitted, in journal order.
fn emit_lost_ranges(
    seat: SeatId,
    ranges: &[LostRange],
    bound: Option<u64>,
    positions: &mut HashMap<SeatId, Position>,
    out: &mut Vec<ReplayItem>,
    limit: usize,
) {
    let mut cursor = positions.get(&seat).copied().unwrap_or(Position(0));
    for range in ranges {
        if let Some(bound) = bound
            && range.through >= bound
        {
            break;
        }
        if range.through <= cursor.0 {
            continue;
        }
        if out.len() >= limit {
            return;
        }
        out.push(
            TranscriptItem {
                seat,
                position: Position(0),
                content: TranscriptContent::Gap {
                    resume_after: Position(range.through),
                },
            }
            .replay(),
        );
        cursor = Position(range.through);
        positions.insert(seat, cursor);
    }
}
