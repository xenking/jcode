//! Level-one fold overlays. The original rows and the ordinary compaction
//! checkpoint keep their original positions. The canonical call is the only
//! copy of the summary.

mod cold_resume;
pub use cold_resume::{ColdResumeApplied, ColdResumeCandidate, ColdResumeDraft};
mod history;
mod projection;
pub(super) use projection::NativeContextRuntime;

use std::ops::Range;

use serde::{Deserialize, Serialize};

use super::{CompactionManager, ContentBlock, Role, TokenFamily};
pub use crate::session::native_context::FoldBlock;
use crate::session::native_context::{FoldLedger, FoldRoute, FoldState};
use crate::session::{Session, StoredMessage};
use history::{History, fingerprint, serialized_fingerprint};
use jcode_compaction_core::content_token_estimate;

const VERSION: u8 = 1;
const OFFER_LOOKBACK: usize = 256;
const RECEIPT_LOOKBACK: usize = 64;
const MAX_PAIRS: usize = 6;
const MAX_OFFERS: usize = 4;
const MAX_BLOCKS: usize = 32;
const MIN_SAVINGS: usize = 128;
const RESTORE_RESERVE: usize = 96;
const STAGE_MIN_TOKENS: usize = 4096;
const STAGE_HINT: &str = "<system-reminder>Earlier completed tool groups may be folded. If this stage is settled, use context status and fold one useful range. Keep current decisions and cite evidence. Skip if uncertain.</system-reminder>";

impl FoldBlock {
    /// Summaries are visible only after their canonical receipt is in view.
    pub fn summary_before<'a>(&self, session: &'a Session, cutoff: usize) -> Option<&'a str> {
        if self.carrier.checked_add(1)? >= cutoff {
            return None;
        }
        self.summary(session)
    }

    pub fn summary<'a>(&self, session: &'a Session) -> Option<&'a str> {
        let ledger = session.native_context_ledger()?.owns(session);
        let (id, input) = input_at(session, self.carrier)?;
        let receipt = receipt_at(session, self.carrier, id)?;
        (ledger && receipt.id == self.id && block_id(&input)? == self.id).then_some(input.summary)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FoldOffer {
    pub candidate: String,
    pub sources: Vec<String>,
    pub before_tokens: usize,
    pub suffix_tokens: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FoldReceipt {
    pub id: String,
    pub before_tokens: usize,
    pub after_tokens: usize,
}

impl FoldReceipt {
    pub fn text(&self) -> String {
        format!(
            "Context fold {} deferred. Estimated tokens before {} after {}. Applies at a safe rebuild after this tool group closes.",
            self.id, self.before_tokens, self.after_tokens
        )
    }

    fn parse(text: &str) -> Option<Self> {
        let (id, rest) = text
            .strip_prefix("Context fold ")?
            .split_once(" deferred. Estimated tokens before ")?;
        let (before, after) = rest.split_once(" after ")?;
        let (after, _) = after.split_once('.')?;
        let (Ok(before_tokens), Ok(after_tokens)) = (before.parse(), after.parse()) else {
            return None;
        };
        let parsed = Self {
            id: id.to_owned(),
            before_tokens,
            after_tokens,
        };
        (text == parsed.text()).then_some(parsed)
    }
}

#[derive(Debug, Deserialize, PartialEq)]
struct FoldInput<'a> {
    action: &'a str,
    candidate: &'a str,
    topic: &'a str,
    summary: &'a str,
    evidence: Vec<String>,
    #[serde(skip)]
    carrier_fingerprint: Option<[u8; 32]>,
}

fn event_fingerprint(session: &Session, index: usize) -> Option<[u8; 32]> {
    let row = session.message_at(index)?;
    serialized_fingerprint(&(
        session.id(),
        session.migration_epoch(),
        index,
        session.has_omitted_response_after(&row.id),
        &row.id,
        &row.role,
        &row.display_role,
        &row.author,
        &row.attachment_data,
        &row.ask,
        &row.memory,
        &row.codemode,
        row.timestamp,
        &row.content,
    ))
}

fn encode_event(index: usize, hash: &[u8; 32]) -> String {
    format!("event:{index}:{}", hex::encode(&hash[..16]))
}

/// Stable reference to one current transcript row, scoped to the session and migration epoch.
pub fn event_ref(session: &Session, index: usize) -> Option<String> {
    event_fingerprint(session, index).map(|hash| encode_event(index, &hash))
}

/// Resolve an event reference against the current canonical row and provenance.
pub fn resolve_event(session: &Session, source: &str) -> Option<usize> {
    let (position, _) = source.strip_prefix("event:")?.split_once(':')?;
    let Ok(position) = position.parse::<usize>() else {
        return None;
    };
    (event_ref(session, position)?.as_str() == source).then_some(position)
}

fn plain_row(row: &StoredMessage, role: Role) -> bool {
    row.role == role
        && row.display_role.is_none()
        && row.author.is_none()
        && row.attachment_data.is_none()
        && row.ask.is_none()
        && row.memory.is_none()
}

fn standalone_call<'a>(
    row: &'a StoredMessage,
    tool_name: &str,
) -> Option<(&'a str, &'a serde_json::Value)> {
    if !plain_row(row, Role::Assistant) {
        return None;
    }
    let mut content = row
        .content
        .iter()
        .filter(|block| !matches!(block, ContentBlock::ReasoningTrace { .. }));
    match (content.next()?, content.next()) {
        (
            ContentBlock::ToolUse {
                id,
                name,
                input,
                thought_signature: None,
            },
            None,
        ) if tool_name.is_empty() || name == tool_name => Some((id, input)),
        _ => None,
    }
}

fn standalone_result<'a>(row: &'a StoredMessage, id: &str) -> Option<(&'a str, bool)> {
    if !plain_row(row, Role::User) {
        return None;
    }
    match row.content.as_slice() {
        [
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            },
        ] if tool_use_id == id => Some((content, is_error.unwrap_or(false))),
        _ => None,
    }
}

fn context_name(name: &str) -> bool {
    matches!(name, "context" | "functions.context")
}

fn input_at(session: &Session, carrier: usize) -> Option<(&str, FoldInput<'_>)> {
    let row = session.message_at(carrier)?;
    if !plain_row(row, Role::Assistant) {
        return None;
    }
    let mut content = row.content.iter().filter(|block| {
        !matches!(
            block,
            ContentBlock::ReasoningTrace { .. }
                | ContentBlock::Text {
                    cache_control: None,
                    ..
                }
        )
    });
    let (
        ContentBlock::ToolUse {
            id,
            name,
            input,
            thought_signature: None,
        },
        None,
    ) = (content.next()?, content.next())
    else {
        return None;
    };
    if !context_name(name) {
        return None;
    }
    let Ok(mut input) = FoldInput::deserialize(input) else {
        if input.get("action").and_then(serde_json::Value::as_str) == Some("fold") {
            crate::logging::debug("Ignoring malformed context fold input");
        }
        return None;
    };
    if input.action != "fold" {
        return None;
    }
    if row
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::Text { .. }))
    {
        input.carrier_fingerprint = Some(event_fingerprint(session, carrier)?);
    }
    Some((id, input))
}

/// Live requests must be recoverable by the same decoder used after restart.
/// Offline replay can still create a proposal before the carrier is appended.
pub fn matches_fold_carrier(session: &Session, call_id: &str, input: &serde_json::Value) -> bool {
    let Some((id, mut saved)) = session
        .message_count()
        .checked_sub(1)
        .and_then(|index| input_at(session, index))
    else {
        return false;
    };
    saved.carrier_fingerprint = None;
    id == call_id && FoldInput::deserialize(input).is_ok_and(|request| request == saved)
}

fn receipt_at(session: &Session, carrier: usize, id: &str) -> Option<FoldReceipt> {
    let (text, error) = standalone_result(session.message_at(carrier + 1)?, id)?;
    if error {
        None
    } else {
        FoldReceipt::parse(text)
    }
}

fn result_handles(text: &str) -> Result<Vec<&str>, &'static str> {
    if text.contains("[Tool output truncated by jcode:") {
        return Err("original result unavailable");
    }
    // Only the envelope owns the handle. Preview lines can contain arbitrary
    // diagnostics (notably "test result: FAILED") and even unrelated handles.
    let Some(first) = text.lines().next() else {
        return Ok(Vec::new());
    };
    let invalid = "malformed result artifact reference";
    let handle = if let Some(header) = first
        .strip_prefix("Context digest (")
        .or_else(|| first.strip_prefix("Result stored ("))
    {
        let (size, tail) = header.split_once(" bytes)").ok_or(invalid)?;
        size.parse::<u64>().map_err(|_| invalid)?;
        if tail == ". Use read_result." {
            #[derive(Deserialize)]
            struct Descriptor<'a> {
                handle: &'a str,
            }
            let (_, body) = text.split_once('\n').ok_or(invalid)?;
            serde_json::from_str::<Descriptor<'_>>(body)
                .map_err(|_| invalid)?
                .handle
        } else {
            let field = tail.strip_prefix(": ").ok_or(invalid)?;
            field.strip_suffix(". Use read_result.").unwrap_or(field)
        }
    } else if let Some(rest) = text.strip_prefix("[elided tool_result ") {
        rest.strip_suffix(']')
            .and_then(|s| s.rsplit_once("; use read_result "))
            .map(|(_, h)| h)
            .ok_or(invalid)?
    } else if let Some((_, field)) = text.rsplit_once("\n[Original: use read_result ") {
        field.strip_suffix(']').ok_or(invalid)?
    } else if text.contains("Context digest ")
        || text.contains("Result stored (")
        || text.contains("[elided tool_result ")
        || text.contains("[Original: use read_result ")
    {
        return Err(invalid);
    } else {
        return Ok(Vec::new());
    };
    let digest = handle.strip_prefix("result:").ok_or(invalid)?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(invalid);
    }
    Ok(vec![handle])
}

fn range_pair(
    session: &Session,
    hist: &History,
    start: usize,
    mut available: impl FnMut(&str) -> bool,
) -> Result<Vec<String>, &'static str> {
    if !hist.boundary(start) || !hist.boundary(start + 2) {
        return Err("parallel or incomplete tool group");
    }
    let call = session.message_at(start).ok_or("missing tool call")?;
    let result = session.message_at(start + 1).ok_or("missing tool result")?;
    let (id, input) = standalone_call(call, "").ok_or("protected call")?;
    let name = call.content.iter().find_map(|block| match block {
        ContentBlock::ToolUse { name, .. } => Some(name.as_str()),
        _ => None,
    });
    let (text, _) = standalone_result(result, id).ok_or("protected tool result")?;
    let finished_background_output = name == Some("bg")
        && matches!(
            input.get("action").and_then(|action| action.as_str()),
            Some("output" | "tail")
        )
        && text.lines().next().is_some_and(|line| {
            line.starts_with("[task ")
                && line.split_once(" · status: ").is_some_and(|(_, status)| {
                    status.starts_with("completed")
                        || status.starts_with("failed")
                        || status.starts_with("superseded")
                })
        });
    if !matches!(
        name,
        Some("bash" | "read" | "grep" | "agentgrep" | "exec" | "codemode")
    ) && !finished_background_output
    {
        return Err("protected tool");
    }
    if input
        .get("run_in_background")
        .and_then(|value| value.as_bool())
        == Some(true)
        || text.lines().take(4).any(|line| {
            line.starts_with("Command started in background")
                || line.starts_with("Command continued in background due to reload.")
                || line.starts_with("Command exceeded the foreground timeout")
                || line.starts_with("Command moved to background")
                || line.starts_with("Bash moved to background")
                || line.starts_with("Tool 'bash' was moved to background")
        })
    {
        return Err("unfinished background operation");
    }
    if matches!(name, Some("codemode" | "exec"))
        && !result.codemode.as_ref().is_some_and(|receipt| {
            use jcode_session_types::CodemodeCallStatus::{Error, Success};
            receipt.calls_omitted == 0
                && receipt.calls.iter().all(|call| {
                    !call.external
                        && matches!(call.status, Success | Error)
                        && matches!(call.tool.as_str(), "read" | "grep" | "agentgrep")
                })
        })
    {
        return Err("unverified nested tool dependencies");
    }
    if !hist.unique_pair(id)
        || session.has_omitted_response_after(&call.id)
        || session.has_omitted_response_after(&result.id)
    {
        return Err("ambiguous or interrupted tool group");
    }
    let handles = result_handles(text)?;
    if handles.iter().any(|handle| !available(handle)) {
        return Err("result artifact unavailable");
    }
    Ok(handles.into_iter().map(str::to_owned).collect())
}

fn verified_handles(
    session: &Session,
    hist: &History,
    range: &Range<usize>,
    mut available: impl FnMut(&str) -> bool,
) -> Result<Vec<String>, &'static str> {
    let mut handles = Vec::new();
    for start in range.clone().step_by(2) {
        for handle in range_pair(session, hist, start, &mut available)? {
            if !handles.contains(&handle) {
                handles.push(handle);
            }
        }
    }
    Ok(handles)
}

fn encode_candidate(hist: &History, range: &Range<usize>) -> Option<String> {
    let prefix = hist.prefix(range.end)?;
    let proof = fingerprint(&[prefix, &range.start.to_be_bytes(), &range.end.to_be_bytes()]);
    Some(format!(
        "range:{}:{}:{}",
        range.start,
        range.end,
        hex::encode(&proof[..16])
    ))
}

fn parse_candidate(hist: &History, token: &str) -> Option<Range<usize>> {
    let (start, rest) = token.strip_prefix("range:")?.split_once(':')?;
    let (end, _) = rest.split_once(':')?;
    let (Ok(start), Ok(end)) = (start.parse::<usize>(), end.parse::<usize>()) else {
        return None;
    };
    let range = start..end;
    if encode_candidate(hist, &range)?.as_str() != token {
        return None;
    }
    let len = range.end.checked_sub(range.start)?;
    (len > 0 && len % 2 == 0 && len <= MAX_PAIRS * 2).then_some(range)
}

fn block_id(input: &FoldInput<'_>) -> Option<String> {
    let hash =
        serialized_fingerprint(&(input.candidate, input.topic, input.summary, &input.evidence))?;
    let hash = input
        .carrier_fingerprint
        .map_or(hash, |carrier| fingerprint(&[&hash, &carrier]));
    Some(format!("fold:{}", hex::encode(&hash[..16])))
}

fn evidence_refs(hist: &History, range: &Range<usize>) -> Vec<String> {
    range
        .clone()
        .map(|index| encode_event(index, &hist.events[index]))
        .collect()
}

fn range_tokens(session: &Session, family: TokenFamily, range: &Range<usize>) -> usize {
    session
        .iter_messages_from(range.start)
        .take(range.len())
        .map(|row| content_token_estimate(family, &row.content))
        .sum()
}

fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

impl FoldLedger {
    fn for_session(session: &Session) -> Self {
        Self {
            version: VERSION,
            session_id: session.id().to_owned(),
            migration_epoch: session.migration_epoch(),
            blocks: Vec::new(),
            cold_resume: None,
        }
    }

    fn owns(&self, session: &Session) -> bool {
        self.version == VERSION
            && self.session_id == session.id()
            && self.migration_epoch == session.migration_epoch()
    }
}

impl CompactionManager {
    fn native_history(&self) -> std::sync::MutexGuard<'_, History> {
        self.native_context
            .history
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn can_offer_native_fold(&self, session: &Session) -> bool {
        session.can_publish_native_context()
            && !self.is_compacting()
            && session
                .native_context_ledger()
                .filter(|ledger| ledger.owns(session))
                .is_none_or(|ledger| ledger.blocks.len() < MAX_BLOCKS)
    }

    /// A one-time, append-only invitation on a new user turn or a closed
    /// milestone. The transcript itself suppresses repeats on resume.
    pub fn native_stage_hint(&self, session: &Session) -> Option<&'static str> {
        if session.message_count() < 8
            || !self.can_offer_native_fold(session)
            || session.has_native_context_blocks()
        {
            return None;
        }
        let tail = session.last_message()?;
        if !plain_row(tail, Role::User) {
            return None;
        }
        let boundary = match tail.content.as_slice() {
            [ContentBlock::Text { text, .. }] => {
                !text.trim_start().starts_with("<system-reminder>")
            }
            [
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error,
                    content,
                },
            ] if !is_error.unwrap_or(false) => {
                let call = session.message_at(session.message_count() - 2)?;
                standalone_call(call, "todo").is_some_and(|(id, _)| id == tool_use_id)
                    || (standalone_call(call, "bash").is_some_and(|(id, _)| id == tool_use_id)
                        && content
                            .lines()
                            .rev()
                            .take(8)
                            .any(|line| line.starts_with("test result: ")))
            }
            _ => false,
        };
        if !boundary {
            return None;
        }
        {
            let mut hist = self.native_history();
            hist.update(session);
            if hist.considered || !hist.boundary(session.message_count()) {
                return None;
            }
        }
        let tokens = self
            .native_context_offers(session)
            .iter()
            .map(|o| o.before_tokens)
            .sum::<usize>();
        (tokens >= STAGE_MIN_TOKENS
            && self.native_context_usage(session, 0).1.saturating_add(512) < self.token_budget())
        .then_some(STAGE_HINT)
    }

    pub fn native_context_offers(&self, session: &Session) -> Vec<FoldOffer> {
        if !self.can_offer_native_fold(session) {
            return Vec::new();
        }
        let mut hist = self.native_history();
        hist.update(session);
        let protected_tail = hist.protected_tail();
        let floor = self
            .compacted_count
            .max(session.message_count().saturating_sub(OFFER_LOOKBACK));
        let mut end = protected_tail;
        let mut offers = Vec::new();
        while end >= floor + 2 && offers.len() < MAX_OFFERS {
            let mut start = end;
            while start >= floor + 2 && end - start < MAX_PAIRS * 2 {
                let next = start - 2;
                let pair = next..start;
                if !hist.safe_suffix(next)
                    || range_pair(session, &hist, next, |_| true).is_err()
                    || session
                        .native_context_ledger()
                        .filter(|ledger| ledger.owns(session))
                        .is_some_and(|ledger| {
                            ledger
                                .blocks
                                .iter()
                                .any(|block| overlaps(&block.range, &pair))
                        })
                {
                    break;
                }
                start = next;
            }
            if start == end {
                end -= 1;
                continue;
            }
            let range = start..end;
            let before_tokens = range_tokens(session, self.family, &range);
            if before_tokens >= MIN_SAVINGS + RESTORE_RESERVE + 128
                && let Some(candidate) = encode_candidate(&hist, &range)
            {
                offers.push(FoldOffer {
                    candidate,
                    sources: evidence_refs(&hist, &range),
                    before_tokens,
                    suffix_tokens: hist.estimated_suffix(session, start, self.family),
                });
            }
            end = start;
        }
        offers
    }

    pub fn prepare_native_fold(
        &self,
        session: &Session,
        candidate: &str,
        topic: &str,
        summary: &str,
        evidence: &[String],
        available: impl FnMut(&str) -> bool,
    ) -> Result<FoldReceipt, String> {
        if !self.can_offer_native_fold(session) {
            return Err("context fold unavailable for this session or checkpoint".into());
        }
        let mut input = FoldInput {
            action: "fold",
            candidate,
            topic,
            summary,
            evidence: evidence.to_vec(),
            carrier_fingerprint: None,
        };
        // Live execution has already saved the assistant row. Bind any text
        // it carries to the receipt through the fold ID.
        let mut carrier = None;
        if let Some((_, mut carried)) = session
            .message_count()
            .checked_sub(1)
            .and_then(|carrier| input_at(session, carrier))
        {
            let binding = carried.carrier_fingerprint.take();
            if carried == input {
                input.carrier_fingerprint = binding;
                carrier = session.message_count().checked_sub(1);
            }
        }
        let mut hist = self.native_history();
        hist.update(session);
        let range = self.candidate_range(session, &hist, &input)?;
        self.candidate_receipt(session, &hist, &range, &input, carrier, available)
            .map(|(receipt, _)| receipt)
            .map_err(str::to_owned)
    }

    fn candidate_range(
        &self,
        session: &Session,
        hist: &History,
        input: &FoldInput<'_>,
    ) -> Result<Range<usize>, &'static str> {
        if input.topic.trim().is_empty()
            || input.topic.len() > 160
            || input.summary.trim().is_empty()
            || input.summary.len() > 2400
            || input.evidence.is_empty()
            || input.evidence.len() > MAX_PAIRS * 2
        {
            return Err("expected bounded topic, summary and evidence");
        }
        let range =
            parse_candidate(hist, input.candidate).ok_or("unknown or stale fold candidate")?;
        if range.start < self.compacted_count
            || range.end > hist.protected_tail()
            || !hist.safe_suffix(range.start)
        {
            return Err("range intersects protected history or checkpoint");
        }
        if session
            .native_context_ledger()
            .filter(|ledger| ledger.owns(session))
            .is_some_and(|ledger| {
                ledger.blocks.iter().any(|block| {
                    overlaps(&block.range, &range)
                        && hist.prefix(block.carrier.saturating_add(2))
                            == Some(&block.acknowledged_prefix)
                })
            })
        {
            return Err("fold range already acknowledged");
        }
        let refs = evidence_refs(hist, &range);
        if input
            .evidence
            .iter()
            .any(|reference| !refs.contains(reference))
            || input
                .evidence
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
                != input.evidence.len()
        {
            return Err("evidence must identify distinct rows in the candidate");
        }
        Ok(range)
    }

    fn candidate_receipt(
        &self,
        session: &Session,
        hist: &History,
        range: &Range<usize>,
        input: &FoldInput<'_>,
        carrier: Option<usize>,
        mut available: impl FnMut(&str) -> bool,
    ) -> Result<(FoldReceipt, Vec<String>), &'static str> {
        let handles = verified_handles(session, hist, range, &mut available)?;
        let id = block_id(input).ok_or("invalid context fold")?;
        let before_tokens = range_tokens(session, self.family, range);
        let modeled_call = ContentBlock::ToolUse {
            id: "context-fold".into(),
            name: "context".into(),
            input: serde_json::json!({
                "action": input.action, "candidate": input.candidate, "topic": input.topic,
                "summary": input.summary, "evidence": input.evidence,
            }),
            thought_signature: None,
        };
        let mut receipt = FoldReceipt {
            id,
            before_tokens,
            after_tokens: 0,
        };
        let result = ContentBlock::ToolResult {
            tool_use_id: "context-fold".into(),
            content: receipt.text(),
            is_error: None,
        };
        // Offline proposals use a floor with headroom for IDs and intent. Live
        // folds and replay must also pay for all retained assistant text.
        let floor = content_token_estimate(self.family, &[modeled_call]).saturating_add(48);
        let retained = carrier
            .and_then(|i| session.message_at(i))
            .map_or(0, |row| content_token_estimate(self.family, &row.content));
        receipt.after_tokens = floor
            .max(retained)
            .saturating_add(content_token_estimate(self.family, &[result]))
            .saturating_add(RESTORE_RESERVE);
        if receipt.before_tokens.saturating_sub(receipt.after_tokens) < MIN_SAVINGS {
            return Err("fold savings do not cover carrier and restore cost");
        }
        Ok((receipt, handles))
    }

    fn block_canon_valid(&self, session: &Session, hist: &History, block: &FoldBlock) -> bool {
        if hist.prefix(block.carrier.saturating_add(2)) != Some(&block.acknowledged_prefix)
            || block.range.start >= block.range.end
            || block.range.end > block.carrier
        {
            return false;
        }
        let Some((tool_id, input)) = input_at(session, block.carrier) else {
            return false;
        };
        let Some(receipt) = receipt_at(session, block.carrier, tool_id) else {
            return false;
        };
        parse_candidate(hist, input.candidate).as_ref() == Some(&block.range)
            && block_id(&input).as_ref() == Some(&block.id)
            && receipt.id == block.id
            && receipt.before_tokens == block.before_tokens
            && receipt.after_tokens == block.after_tokens
            && input.topic == block.topic
            && input.evidence == block.evidence
            && evidence_refs(hist, &block.range) == block.sources
    }

    pub fn native_context_blocks<'a>(&self, session: &'a Session) -> Vec<&'a FoldBlock> {
        let Some(ledger) = session
            .native_context_ledger()
            .filter(|ledger| session.can_publish_native_context() && ledger.owns(session))
        else {
            return Vec::new();
        };
        let mut hist = self.native_history();
        hist.update(session);
        ledger
            .blocks
            .iter()
            .filter(|block| self.block_canon_valid(session, &hist, block))
            .collect()
    }
}

#[cfg(test)]
mod tests;
