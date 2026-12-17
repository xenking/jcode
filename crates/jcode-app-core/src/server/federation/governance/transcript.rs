//! Durable per-seat transcript journal projected from the stored session.
//!
//! The Harness API events are live only. The stored session transcript in
//! `crate::session` is durable across a daemon restart and carries a stable id
//! per record, so transcript items are derived from it. The governance store
//! keeps one append-only journal per swarm: each entry carries the seat, a
//! durable per-seat position and the item itself. Only this module's
//! subscriber task reads stored sessions, so a slow subscriber never holds a
//! turn and memory stays bounded to one delivery batch.

use std::{
    collections::{BTreeMap, HashMap},
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use jcode_federation_types::{
    OpId,
    governance::{Position, ReplayItem, SeatId, SwarmId, TurnStop},
};
use serde::{Deserialize, Serialize};

use crate::{
    message::{ContentBlock, Role},
    session::{
        Session, StoredDisplayRole, StoredMessage, StoredReplayEvent, StoredReplayEventKind,
    },
};

/// One text-bearing field of an item is capped at this many UTF-8 bytes.
pub(super) const MAX_TEXT_BYTES: usize = 16 * 1024;
/// Retained journal items per swarm. Older positions become a gap.
const MAX_RETAINED_ITEMS: usize = 4096;
/// Stored assistant text markers that end a turn as interrupted.
const USER_CANCELLED_MARKER: &str = "[generation cancelled by the user]";
/// How often a permitted subscription looks for new stored transcript records.
pub(super) const POLL_INTERVAL: Duration = Duration::from_millis(500);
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

/// Ingest activation point for one seat. Existing stored history before this
/// point is not replayed, like G1 native activity before a binding.
#[derive(Clone, Serialize, Deserialize)]
struct SeatFloor {
    session: String,
    messages: usize,
    replays: usize,
    anchor: Option<String>,
    activated_at: DateTime<Utc>,
    /// True after compaction rewrote the stored arrays: fold from zero but
    /// ignore records older than activation.
    #[serde(default)]
    filtered: bool,
    /// Highest position ever emitted for this seat.
    #[serde(default)]
    emitted: u64,
    /// Last position evicted by the retention cap. Zero when none.
    #[serde(default)]
    evicted: u64,
    /// Next durable position to assign.
    #[serde(default)]
    next_position: u64,
    /// Incremental fold cursor after the last successful sync.
    #[serde(default)]
    scan: ScanState,
    /// Candidates already committed to the journal by a crashed append whose
    /// state write was lost; they must be skipped from `scan`.
    #[serde(default)]
    pending_commit: u64,
    /// Prefix of `pending_commit` that retention already evicted.
    #[serde(default)]
    pending_evicted: u64,
    /// Session model observed at the previous sync, for turn attribution.
    #[serde(default)]
    observed_model: Option<String>,
    /// True after a seat departed the authorized swarm and its final stored
    /// records were ingested. Later private activity is not journaled.
    #[serde(default)]
    closed: bool,
}

/// Everything needed to continue folding the stored transcript from where
/// the last successful sync stopped.
#[derive(Clone, Default, Serialize, Deserialize)]
struct ScanState {
    #[serde(default)]
    messages: usize,
    #[serde(default)]
    replays: usize,
    #[serde(default)]
    last_message_time: Option<i64>,
    /// Message id at `messages - 1`, used to detect a rewound history.
    #[serde(default)]
    anchor: Option<String>,
    #[serde(default)]
    in_turn: bool,
    #[serde(default)]
    interrupted: bool,
    #[serde(default)]
    pending: HashMap<String, String>,
    #[serde(default)]
    usage: UsageFold,
}

pub(super) struct Transcript {
    root: PathBuf,
    journals: Mutex<HashMap<SwarmId, SwarmJournal>>,
}

#[derive(Default)]
struct SwarmJournal {
    floors: BTreeMap<String, SeatFloor>,
    entries: Vec<JournalLine>,
    loaded: bool,
    stamps: HashMap<SeatId, FileStamp>,
}

#[derive(Clone, PartialEq, Eq)]
struct FileStamp {
    snapshot: Option<(u64, i64)>,
    journal: Option<(u64, i64)>,
}

struct Candidate {
    source: String,
    time: i64,
    content: TranscriptContent,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct UsageFold {
    input: u64,
    output: u64,
    cache_read: Option<u64>,
    cache_creation: Option<u64>,
    any: bool,
}

impl UsageFold {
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

#[derive(Default)]
struct Fold {
    pending: HashMap<String, String>,
    usage: UsageFold,
    in_turn: bool,
    interrupted: bool,
}

impl Fold {
    fn from_scan(scan: &ScanState) -> Self {
        Self {
            pending: scan.pending.clone(),
            usage: scan.usage.clone(),
            in_turn: scan.in_turn,
            interrupted: scan.interrupted,
        }
    }

    fn into_scan(
        self,
        messages: usize,
        replays: usize,
        last_message_time: Option<i64>,
        anchor: Option<String>,
    ) -> ScanState {
        ScanState {
            messages,
            replays,
            last_message_time,
            anchor,
            in_turn: self.in_turn,
            interrupted: self.interrupted,
            pending: self.pending,
            usage: self.usage,
        }
    }
}

impl Fold {
    fn add_message(
        &mut self,
        message: &StoredMessage,
        model: &Option<String>,
        out: &mut Vec<Candidate>,
    ) {
        let (time, source_prefix) = record_keys(message);
        match message.role {
            Role::User => self.add_user(message, time, out),
            Role::Assistant => self.add_assistant(message, &source_prefix, time, out),
        }
    }

    fn add_user(&mut self, message: &StoredMessage, time: i64, out: &mut Vec<Candidate>) {
        let has_tool_result = message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolResult { .. }));
        if has_tool_result {
            for (block_index, block) in message.content.iter().enumerate() {
                let ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } = block
                else {
                    continue;
                };
                let name = match self.pending.remove(tool_use_id) {
                    Some(name) => name,
                    None => "unknown".to_owned(),
                };
                let (output, truncated) = cap_text(content);
                out.push(Candidate {
                    source: format!("m:{}:tool:{block_index}:{tool_use_id}", message.id),
                    time,
                    content: TranscriptContent::ToolCall {
                        call_id: tool_use_id.clone(),
                        name,
                        output,
                        is_error: is_error.unwrap_or(false),
                        truncated,
                    },
                });
            }
            return;
        }
        let text = join_text(&message.content);
        if text.trim().is_empty() {
            return;
        }
        if message.display_role == Some(StoredDisplayRole::InterruptionNotice) {
            let prefix = format!("m:{}", message.id);
            let model = None;
            self.emit_end(&prefix, time, TurnStop::Interrupted, &model, out);
            return;
        }
        let (text, truncated) = cap_text(&text);
        out.push(Candidate {
            source: format!("m:{}:prompt", message.id),
            time,
            content: TranscriptContent::Prompt {
                text,
                display_role: message.display_role.map(StoredDisplayRole::wire_name),
                truncated,
            },
        });
        self.in_turn = true;
    }

    fn add_assistant(
        &mut self,
        message: &StoredMessage,
        source_prefix: &str,
        time: i64,
        out: &mut Vec<Candidate>,
    ) {
        for (block_index, block) in message.content.iter().enumerate() {
            if let ContentBlock::ToolUse { id, name, .. } = block {
                let key = if id.is_empty() {
                    format!("anonymous-{block_index}")
                } else {
                    id.clone()
                };
                self.pending.insert(key, name.clone());
            }
        }
        let text = join_text(&message.content);
        let interrupted = interrupted_text(&text);
        self.in_turn = true;
        if interrupted {
            self.interrupted = true;
        }
        if !text.trim().is_empty() {
            let (text, truncated) = cap_text(&text);
            out.push(Candidate {
                source: format!("{source_prefix}:text"),
                time,
                content: TranscriptContent::Message { text, truncated },
            });
        }
        if let Some(usage) = &message.token_usage {
            self.usage.add(usage);
        }
    }

    fn add_replay(
        &mut self,
        event: &StoredReplayEvent,
        model: &Option<String>,
        out: &mut Vec<Candidate>,
    ) {
        let StoredReplayEventKind::DisplayMessage { role, content, .. } = &event.kind else {
            return;
        };
        let time = event.timestamp.timestamp_micros();
        let prefix = format!("r:{time}");
        match role.as_str() {
            "turn_end" => {
                if !self.in_turn {
                    return;
                }
                let stop_reason = if self.interrupted {
                    TurnStop::Interrupted
                } else {
                    match content.trim() {
                        "failed" => TurnStop::Failed,
                        "interrupted" => TurnStop::Interrupted,
                        _ => TurnStop::Completed,
                    }
                };
                self.emit_end(&prefix, time, stop_reason, model, out);
            }
            "error" => {
                let (message, truncated) = cap_text(content);
                out.push(Candidate {
                    source: format!("{prefix}:error"),
                    time,
                    content: TranscriptContent::TurnError { message, truncated },
                });
                if self.in_turn {
                    self.emit_end(&prefix, time, TurnStop::Failed, model, out);
                }
            }
            _ => {}
        }
    }

    /// Emit the turn end and, once per turn, the summed usage and model.
    fn emit_end(
        &mut self,
        source_prefix: &str,
        time: i64,
        stop_reason: TurnStop,
        model: &Option<String>,
        out: &mut Vec<Candidate>,
    ) {
        out.push(Candidate {
            source: format!("{source_prefix}:turn_end"),
            time,
            content: TranscriptContent::TurnEnd { stop_reason },
        });
        if self.usage.any {
            let usage = std::mem::take(&mut self.usage);
            out.push(Candidate {
                source: format!("{source_prefix}:usage"),
                time,
                content: TranscriptContent::Usage {
                    model: model.clone(),
                    input_tokens: usage.input,
                    output_tokens: usage.output,
                    cache_read_tokens: usage.cache_read,
                    cache_creation_tokens: usage.cache_creation,
                },
            });
        }
        self.pending.clear();
        self.in_turn = false;
        self.interrupted = false;
    }
}

/// Stable source keys for a stored record. Message ids are the record's own
/// identity; replay events are keyed by their stored timestamp.
fn record_keys(message: &StoredMessage) -> (i64, String) {
    let time = message
        .timestamp
        .map(|timestamp| timestamp.timestamp_micros())
        .unwrap_or(i64::MIN);
    (time, format!("m:{}", message.id))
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

/// A partial assistant response checkpointed by a user cancel or a server
/// reload carries this durable marker in its stored text.
fn interrupted_text(text: &str) -> bool {
    text.contains(USER_CANCELLED_MARKER)
        || text.contains(crate::session::RELOAD_INTERRUPTED_MARKER.trim())
}

/// Cut on a char boundary and mark the item truncated.
fn cap_text(text: &str) -> (String, bool) {
    if text.len() <= MAX_TEXT_BYTES {
        return (text.to_owned(), false);
    }
    let mut end = MAX_TEXT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

fn derive(
    session: &Session,
    start: &ScanState,
    filter_after: Option<i64>,
    model: Option<&str>,
) -> (Vec<Candidate>, ScanState) {
    let messages: Vec<&StoredMessage> = session.iter_messages().collect();
    let replays = session.replay_events();
    let model = model.map(str::to_owned);
    let mut out = Vec::new();
    let mut fold = Fold::from_scan(start);
    let mut message_index = start.messages.min(messages.len());
    let mut replay_index = start.replays.min(replays.len());
    let mut last_message_time = start.last_message_time;
    loop {
        let next_message = messages.get(message_index).map(|message| {
            message
                .timestamp
                .map(|timestamp| timestamp.timestamp_micros())
                .or(last_message_time)
                .unwrap_or(i64::MIN)
        });
        let next_replay = replays
            .get(replay_index)
            .map(|event| event.timestamp.timestamp_micros());
        let take_message = match (next_message, next_replay) {
            (None, None) => break,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some(message), Some(replay)) => message <= replay,
        };
        if take_message {
            let message = messages[message_index];
            if let Some(timestamp) = message.timestamp {
                last_message_time = Some(timestamp.timestamp_micros());
            }
            fold.add_message(message, &model, &mut out);
            message_index += 1;
        } else {
            fold.add_replay(&replays[replay_index], &model, &mut out);
            replay_index += 1;
        }
    }
    if let Some(cutoff) = filter_after {
        out.retain(|candidate| candidate.time >= cutoff);
    }
    let anchor = messages.last().map(|message| message.id.clone());
    let scan = fold.into_scan(messages.len(), replays.len(), last_message_time, anchor);
    (out, scan)
}

fn file_stamp(path: &Path) -> Result<Option<(u64, i64)>> {
    match std::fs::metadata(path) {
        Ok(metadata) => {
            let modified = metadata.modified().map_or(0, |time| {
                match time.duration_since(std::time::UNIX_EPOCH) {
                    Ok(duration) => i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX),
                    Err(error) => -i64::try_from(error.duration().as_nanos()).unwrap_or(i64::MAX),
                }
            });
            Ok(Some((metadata.len(), modified)))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("stat {}", path.display())),
    }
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
        Ok(Self {
            root,
            journals: Mutex::new(HashMap::new()),
        })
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
        journal.stamps.clear();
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
            // A crash mid-append leaves a partial trailing line. Drop it; the
            // next sync derives those items again from the stored session.
            let file = OpenOptions::new()
                .write(true)
                .open(&path)
                .with_context(|| format!("open {} for truncation", path.display()))?;
            file.set_len(valid as u64)
                .with_context(|| format!("truncate {}", path.display()))?;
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
        let mut seats = Vec::new();
        for (key, floor) in &journal.floors {
            match key.parse::<OpId>() {
                Ok(op) => seats.push((SeatId(op), floor.session.clone())),
                Err(error) => crate::logging::debug(&format!(
                    "governance transcript state key {key} is not a seat id: {error}"
                )),
            }
        }
        for (seat, _) in seats {
            let key = seat_key(seat);
            let first = first_position.get(&seat).copied();
            let last = last_position.get(&seat).copied();
            if let Some(floor) = journal.floors.get_mut(&key) {
                if let Some(first) = first {
                    floor.evicted = floor.evicted.max(first.saturating_sub(1));
                }
                if let Some(last) = last
                    && last > floor.emitted
                {
                    // A crash after the journal append and before the state
                    // write: every candidate between the saved emitted count
                    // and the last durable position was already committed,
                    // including ones retention may have evicted since.
                    let committed = last - floor.emitted;
                    let evicted_committed =
                        floor.evicted.saturating_sub(floor.emitted).min(committed);
                    floor.emitted = last;
                    floor.next_position = floor.next_position.max(last.saturating_add(1));
                    floor.pending_commit = floor.pending_commit.saturating_add(committed);
                    floor.pending_evicted = floor.pending_evicted.saturating_add(evicted_committed);
                }
            }
        }
        if trim(&mut journal.entries, &mut journal.floors) {
            rewrite(&self.journal_path(swarm), &journal.entries)?;
            crate::storage::write_json_secret(&self.state_path(swarm), &journal.floors)?;
        }
        journal.loaded = true;
        Ok(())
    }

    /// Read any new stored transcript records for these seats and append
    /// their items to the durable journal. Existing history before a seat is
    /// first observed is not replayed.
    pub(super) fn sync(&self, swarm: SwarmId, seats: &[(SeatId, String)]) -> Result<()> {
        let mut journals = self
            .journals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let journal = journals.entry(swarm).or_default();
        if !journal.loaded {
            self.load(swarm, journal)?;
        }
        // Live seats stay in scope. A previously observed seat that is no
        // longer in the bound swarm gets one final sync for records saved
        // just before departure, then a closed boundary; later private
        // activity is not journaled.
        let mut targets: Vec<(SeatId, String, bool)> = seats
            .iter()
            .map(|(seat, session)| (*seat, session.clone(), true))
            .collect();
        let mut known = Vec::new();
        for (key, floor) in &journal.floors {
            match key.parse::<OpId>() {
                Ok(op) if !floor.closed => known.push((SeatId(op), floor.session.clone())),
                Ok(_) => {}
                Err(error) => crate::logging::debug(&format!(
                    "governance transcript state key {key} is not a seat id: {error}"
                )),
            }
        }
        for pair in known {
            if !targets.iter().any(|(seat, _, _)| *seat == pair.0) {
                targets.push((pair.0, pair.1, false));
            }
        }
        for (seat, session_id, live) in &targets {
            let seat = *seat;
            let live = *live;
            let snapshot_path = crate::session::session_path(session_id)?;
            let journal_path = crate::session::session_journal_path(session_id)?;
            let stamp = FileStamp {
                snapshot: file_stamp(&snapshot_path)?,
                journal: file_stamp(&journal_path)?,
            };
            let key = seat_key(seat);
            let known_floor = journal
                .floors
                .get(&key)
                .is_some_and(|floor| &floor.session == session_id);
            if !known_floor && stamp.snapshot.is_none() {
                // The seat has not stored a session yet. Activate at zero so
                // its first saved turn is replayed rather than skipped.
                journal.floors.insert(
                    key.clone(),
                    SeatFloor {
                        session: session_id.clone(),
                        messages: 0,
                        replays: 0,
                        anchor: None,
                        activated_at: Utc::now(),
                        filtered: false,
                        emitted: 0,
                        evicted: 0,
                        next_position: 1,
                        scan: ScanState::default(),
                        pending_commit: 0,
                        pending_evicted: 0,
                        observed_model: None,
                        closed: false,
                    },
                );
                journal.stamps.insert(seat, stamp);
                crate::storage::write_json_secret(&self.state_path(swarm), &journal.floors)?;
                continue;
            }
            if known_floor && journal.stamps.get(&seat) == Some(&stamp) {
                continue;
            }
            if known_floor && stamp.snapshot.is_none() {
                // The stored session disappeared after activation. Remember
                // the stamp until it reappears instead of reading every poll.
                journal.stamps.insert(seat, stamp);
                continue;
            }
            let session = match Session::load(session_id) {
                Ok(session) => session,
                Err(error) => {
                    crate::logging::debug(&format!(
                        "governance transcript cannot read session {session_id}: {error:#}"
                    ));
                    continue;
                }
            };
            let replays = session.replay_events();
            let message_count = session.message_count();
            let mut floor_changed = false;
            let mut floor = match journal
                .floors
                .get(&key)
                .filter(|floor| &floor.session == session_id)
                .cloned()
            {
                Some(mut floor) => {
                    if floor.next_position == 0 {
                        floor.next_position = floor.emitted.saturating_add(1).max(1);
                    }
                    if live && floor.closed {
                        // Rejoined the authorized swarm: resume after the
                        // out-of-swarm history instead of replaying it.
                        let anchor = if message_count > 0 {
                            session
                                .message_at(message_count - 1)
                                .map(|message| message.id.clone())
                        } else {
                            None
                        };
                        let last_message_time = if message_count > 0 {
                            session
                                .message_at(message_count - 1)
                                .and_then(|message| message.timestamp)
                                .map(|timestamp| timestamp.timestamp_micros())
                        } else {
                            None
                        };
                        floor.messages = message_count;
                        floor.replays = replays.len();
                        floor.anchor = anchor.clone();
                        floor.activated_at = Utc::now();
                        floor.filtered = false;
                        floor.scan = ScanState {
                            messages: message_count,
                            replays: replays.len(),
                            last_message_time,
                            anchor,
                            in_turn: false,
                            interrupted: false,
                            pending: HashMap::new(),
                            usage: UsageFold::default(),
                        };
                        floor.closed = false;
                        floor_changed = true;
                    }
                    floor
                }
                None => {
                    let messages = message_count;
                    let anchor = if messages > 0 {
                        session
                            .message_at(messages - 1)
                            .map(|message| message.id.clone())
                    } else {
                        None
                    };
                    // Fold the existing prefix only to recover pending tool
                    // names and in-progress turn usage; nothing before
                    // activation is emitted.
                    let (_, scan) = derive(&session, &ScanState::default(), None, None);
                    floor_changed = true;
                    SeatFloor {
                        session: session_id.clone(),
                        messages,
                        replays: replays.len(),
                        anchor,
                        activated_at: Utc::now(),
                        filtered: false,
                        emitted: 0,
                        evicted: 0,
                        next_position: 1,
                        scan,
                        pending_commit: 0,
                        pending_evicted: 0,
                        observed_model: None,
                        closed: false,
                    }
                }
            };
            let moved = floor.messages > 0
                && session
                    .message_at(floor.messages - 1)
                    .map(|message| &message.id)
                    != floor.anchor.as_ref();
            let activation_moved =
                message_count < floor.messages || replays.len() < floor.replays || moved;
            let scan_moved = floor.scan.messages > 0
                && session
                    .message_at(floor.scan.messages - 1)
                    .map(|message| &message.id)
                    != floor.scan.anchor.as_ref();
            if activation_moved {
                // Compaction rewrote the stored history. Fold from zero but
                // keep only records from activation onward.
                floor.messages = 0;
                floor.replays = 0;
                floor.anchor = None;
                floor.filtered = true;
                floor_changed = true;
            }
            let mut rebuild = activation_moved;
            if scan_moved && !activation_moved {
                // A rewind replaced messages after the activation anchor.
                // Rebuild from that anchor and skip sources already journaled.
                rebuild = true;
            }
            let rebuild_start = if rebuild {
                if activation_moved {
                    ScanState::default()
                } else {
                    let last_message_time = if floor.messages > 0 {
                        session
                            .message_at(floor.messages - 1)
                            .and_then(|message| message.timestamp)
                            .map(|timestamp| timestamp.timestamp_micros())
                    } else {
                        None
                    };
                    ScanState {
                        messages: floor.messages,
                        replays: floor.replays,
                        last_message_time,
                        anchor: floor.anchor.clone(),
                        in_turn: false,
                        interrupted: false,
                        pending: HashMap::new(),
                        usage: UsageFold::default(),
                    }
                }
            } else {
                floor.scan.clone()
            };
            let rebuild_map = rebuild.then(|| {
                journal
                    .entries
                    .iter()
                    .filter(|line| line.item.seat == seat)
                    .map(|line| (line.source.clone(), line.item.position.0))
                    .collect::<HashMap<_, _>>()
            });
            let filter_after = floor
                .filtered
                .then_some(floor.activated_at.timestamp_micros());
            let current_model = session.model().map(str::to_owned);
            let attributed_model = match &floor.observed_model {
                None => current_model.clone(),
                Some(previous) if current_model.as_deref() == Some(previous.as_str()) => {
                    current_model.clone()
                }
                Some(_) => None,
            };
            floor.observed_model = current_model;
            let (candidates, new_scan) = derive(
                &session,
                &rebuild_start,
                filter_after,
                attributed_model.as_deref(),
            );
            let committed_sources = if rebuild_map.is_none() && floor.pending_commit > 0 {
                Some(
                    journal
                        .entries
                        .iter()
                        .filter(|line| line.item.seat == seat)
                        .map(|line| (line.source.clone(), line.item.position.0))
                        .collect::<HashMap<_, _>>(),
                )
            } else {
                None
            };
            let previous_last_time = floor.scan.last_message_time;
            let mut pending_evicted = floor.pending_evicted;
            let mut ordinal = 0u64;
            let mut next_position = floor.next_position.max(1);
            let mut emitted = floor.emitted;
            let mut new_lines = Vec::new();
            for candidate in candidates {
                if let Some(sources) = &rebuild_map {
                    ordinal = ordinal.saturating_add(1);
                    // Positions evicted before a rewind were still emitted.
                    // Old records carry timestamps up to the previous scan
                    // cursor; replacement records are newer.
                    if ordinal <= floor.evicted
                        && previous_last_time.is_none_or(|last_time| candidate.time <= last_time)
                    {
                        emitted = emitted.max(ordinal);
                        next_position = next_position.max(ordinal.saturating_add(1));
                        continue;
                    }
                    if let Some(position) = sources.get(&candidate.source) {
                        emitted = emitted.max(*position);
                        next_position = next_position.max(position.saturating_add(1));
                        continue;
                    }
                } else if let Some(sources) = &committed_sources {
                    if let Some(position) = sources.get(&candidate.source) {
                        // Committed before the state write was lost.
                        emitted = emitted.max(*position);
                        next_position = next_position.max(position.saturating_add(1));
                        continue;
                    }
                    if pending_evicted > 0 {
                        // Early part of that committed batch was already
                        // evicted by retention; later candidates are checked
                        // by source above.
                        pending_evicted -= 1;
                        continue;
                    }
                }
                let position_value = next_position.max(emitted.saturating_add(1));
                let position = Position(position_value);
                next_position = position_value.saturating_add(1);
                emitted = emitted.max(position_value);
                let item = TranscriptItem {
                    seat,
                    position,
                    content: candidate.content,
                };
                new_lines.push(JournalLine {
                    source: candidate.source,
                    item,
                });
            }
            let appended = !new_lines.is_empty();
            if appended {
                // Apply nothing to the in-memory journal or state until the
                // durable append succeeds. A failed append truncates any
                // partial line so the next poll retries cleanly.
                append(&self.journal_path(swarm), &new_lines)?;
                journal.entries.extend(new_lines);
            }
            floor.next_position = next_position;
            floor.emitted = emitted;
            floor.scan = new_scan;
            floor.pending_commit = 0;
            floor.pending_evicted = 0;
            if !live {
                // Final records saved before departure are now ingested;
                // later private activity is outside the mission scope.
                floor.closed = true;
            }
            journal.floors.insert(key, floor);
            if floor_changed || appended || rebuild {
                // Keep the journal bounded independently of delivery.
                if trim(&mut journal.entries, &mut journal.floors) {
                    rewrite(&self.journal_path(swarm), &journal.entries)?;
                }
            }
            journal.stamps.insert(seat, stamp);
            crate::storage::write_json_secret(&self.state_path(swarm), &journal.floors)?;
        }
        Ok(())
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
        let journals = self
            .journals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(journal) = journals.get(&swarm) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut known: Vec<(SeatId, Position)> = Vec::new();
        for (key, floor) in &journal.floors {
            match key.parse::<OpId>() {
                Ok(op) => known.push((SeatId(op), Position(floor.evicted))),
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
                break;
            }
            let item = &entry.item;
            let after = positions.get(&item.seat).copied().unwrap_or(Position(0));
            if item.position <= after {
                continue;
            }
            out.push(item.replay());
            positions.insert(item.seat, item.position);
        }
        out
    }
}

fn encode_lines(lines: &[JournalLine]) -> Result<String> {
    let mut body = String::new();
    for line in lines {
        body.push_str(&serde_json::to_string(line).context("encode transcript journal entry")?);
        body.push('\n');
    }
    Ok(body)
}

/// Keep only the newest retained items. Removed positions are remembered per
/// seat so a client resuming from one receives a gap.
fn trim(entries: &mut Vec<JournalLine>, floors: &mut BTreeMap<String, SeatFloor>) -> bool {
    if entries.len() <= MAX_RETAINED_ITEMS {
        return false;
    }
    let excess = entries.len() - MAX_RETAINED_ITEMS;
    for line in entries.drain(..excess) {
        let key = seat_key(line.item.seat);
        if let Some(floor) = floors.get_mut(&key) {
            floor.evicted = floor.evicted.max(line.item.position.0);
        }
    }
    true
}

fn open_owner_file(path: &Path, truncate: bool) -> Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.create(true).write(true);
    if truncate {
        options.truncate(true);
    } else {
        options.append(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(path)
        .with_context(|| format!("open transcript journal {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("secure transcript journal {}", path.display()))?;
    }
    Ok(file)
}

fn rewrite(path: &Path, lines: &[JournalLine]) -> Result<()> {
    let temporary = path.with_extension("jsonl.tmp");
    let body = encode_lines(lines)?;
    let mut file = open_owner_file(&temporary, true)?;
    file.write_all(body.as_bytes())
        .with_context(|| format!("write transcript journal {}", temporary.display()))?;
    file.flush()
        .with_context(|| format!("flush transcript journal {}", temporary.display()))?;
    drop(file);
    std::fs::rename(&temporary, path)
        .with_context(|| format!("replace transcript journal {}", path.display()))?;
    Ok(())
}

fn truncate_to(path: &Path, len: u64) -> Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .with_context(|| format!("open {} for truncation", path.display()))?;
    file.set_len(len)
        .with_context(|| format!("truncate {}", path.display()))
}

fn append(path: &Path, lines: &[JournalLine]) -> Result<()> {
    let body = encode_lines(lines)?;
    let original = match std::fs::metadata(path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("stat transcript journal {}", path.display()));
        }
    };
    let mut file = open_owner_file(path, false)?;
    let write = file.write_all(body.as_bytes()).and_then(|()| file.flush());
    if let Err(error) = write {
        if let Err(truncate_error) = truncate_to(path, original) {
            crate::logging::warn(&format!(
                "governance transcript could not roll back partial append: {truncate_error:#}"
            ));
        }
        return Err(error).with_context(|| format!("append transcript journal {}", path.display()));
    }
    Ok(())
}
