use super::{Agent, ContentBlock, Message, Role, Session, StoredDisplayRole};
use crate::comm_format::{AWAIT_RESOLVED_GUIDANCE, WORKER_REPORTED_GUIDANCE};
use jcode_session_types::{StoredMessage, WakeKind};
use std::collections::{HashMap, HashSet};

const FINISHED: &str = "🐝 **Swarm await finished**";
const PENDING: &str = "🐝 **Swarm await still pending**";
const STATUSES: &str = "\nMember statuses:\n";
const REPORTS: &str = "\nRecent outputs:\n";
const LEGACY_PENDING_GUIDANCE: &str = "A swarm await you started is still pending. Check on the members, reassign or stop stuck work, and keep waiting only if it is still useful.";

pub(super) fn await_notice(row: &StoredMessage) -> Option<&str> {
    let from_await = match row.display_role {
        Some(StoredDisplayRole::System) => true,
        Some(StoredDisplayRole::AutomaticWake(kinds)) => kinds
            .iter()
            .any(|kind| matches!(kind, WakeKind::AwaitPending | WakeKind::AwaitResolved)),
        _ => false,
    };
    match (&row.role, row.content.as_ref()) {
        (Role::User, [ContentBlock::Text { text, .. }]) if from_await && is_await_notice(text) => {
            Some(text)
        }
        _ => None,
    }
}

pub(super) fn is_await_notice(text: &str) -> bool {
    text.starts_with(FINISHED) || text.starts_with(PENDING)
}

impl Agent {
    pub(super) fn shape_context_reminders(session: &Session, messages: &mut Vec<Message>) {
        Self::shape_pinned_modes(session, messages);
        shape_await_notices(session, messages);
        dedup_guidance(session, messages);
    }
}

fn dedup_guidance(session: &Session, messages: &mut Vec<Message>) {
    let mut seen = HashSet::new();
    let rows: HashMap<_, _> = session
        .iter_messages()
        .filter_map(|row| {
            if row.display_role != Some(StoredDisplayRole::System) {
                return None;
            }
            let [ContentBlock::Text { text, .. }] = row.content.as_ref() else {
                return None;
            };
            let body = text
                .strip_prefix("<system-reminder>\n")?
                .strip_suffix("\n</system-reminder>")?;
            let kind = [
                AWAIT_RESOLVED_GUIDANCE,
                LEGACY_PENDING_GUIDANCE,
                WORKER_REPORTED_GUIDANCE,
            ]
            .iter()
            .position(|candidate| *candidate == body)?;
            Some(((row.timestamp, text.as_str()), kind))
        })
        .collect();
    if rows.len() > 1 {
        messages.retain(|message| {
            if let (Role::User, [ContentBlock::Text { text, .. }]) =
                (&message.role, message.content.as_ref())
                && let Some(&kind) = rows.get(&(message.timestamp, text.as_str()))
            {
                return seen.insert(kind);
            }
            true
        });
    }
}

fn shape_await_notices(session: &Session, messages: &mut [Message]) {
    let source: HashMap<_, _> = session
        .iter_messages_from(
            session
                .compaction()
                .as_ref()
                .map_or(0, |state| state.compacted_count),
        )
        .filter_map(|row| {
            let text = await_notice(row)?;
            Some(((row.timestamp, text), text))
        })
        .collect();
    if source.len() < 2 {
        return;
    }
    let mut seen = HashMap::new();
    for message in messages {
        if let (Role::User, [ContentBlock::Text { text, .. }]) =
            (&message.role, message.content.as_ref())
            && let Some(&canonical) = source.get(&(message.timestamp, text.as_str()))
            && let Some(shaped) = compact(canonical, &mut seen)
            && let [ContentBlock::Text { text, .. }] = message.content.as_mut()
        {
            *text = shaped;
        }
    }
}

type ReportsSeen<'a> = HashMap<&'a str, (&'a str, Option<&'a str>)>;

fn identity_and_status(value: &str) -> Option<(&str, &str)> {
    let (label, status) = value.strip_suffix(')')?.rsplit_once(" (")?;
    (!label.is_empty() && !status.is_empty() && !status.contains(['(', ')']))
        .then_some((label, status))
}

fn compact<'a>(text: &'a str, seen: &mut ReportsSeen<'a>) -> Option<String> {
    let (head, reports) = text.split_once(REPORTS).unwrap_or((text, ""));
    let (_, roster) = head.split_once(STATUSES)?;
    let mut statuses = HashMap::new();
    for line in roster.trim_end().lines() {
        let row = line
            .strip_prefix("  ✓ ")
            .or_else(|| line.strip_prefix("  ✗ "))?;
        let (member, status) = identity_and_status(row)?;
        if statuses.insert(member, status).is_some() {
            return None;
        }
    }
    let mut entries = Vec::new();
    let mut members = HashSet::new();
    let mut offset = 0;
    for line in reports.split_inclusive('\n') {
        if let Some(header) = line
            .strip_prefix("--- ")
            .and_then(|line| line.strip_suffix(" ---\n"))
        {
            let (member, status) = identity_and_status(header)?;
            if statuses.get(member) != Some(&status) || !members.insert(member) {
                return None;
            }
            entries.push((offset, offset + line.len(), member, status));
        }
        offset += line.len();
    }
    if !reports.is_empty()
        && !entries
            .first()
            .is_some_and(|entry| reports[..entry.0].trim().is_empty())
    {
        return None;
    }
    let mut retained = Vec::new();
    for (index, &(start, body, member, status)) in entries.iter().enumerate() {
        let end = entries
            .get(index + 1)
            .map_or(reports.len(), |entry| entry.0);
        let current = (status, Some(reports[body..end].trim()));
        if seen.insert(member, current) != Some(current) {
            retained.push(&reports[start..end]);
        }
    }
    for (member, status) in statuses {
        if seen.get(member).is_none_or(|&(prior, _)| status != prior) {
            seen.insert(member, (status, None));
        }
    }
    if retained.len() == entries.len() {
        return None;
    }
    let mut output = head.to_owned();
    if !retained.is_empty() {
        output.push_str(REPORTS);
        output.push('\n');
        for section in retained {
            output.push_str(section);
        }
    }
    Some(output)
}
