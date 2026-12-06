use super::{Agent, ContentBlock, Message, Role, Session, StoredDisplayRole};
use crate::comm_format::{
    AWAIT_RESOLVED_GUIDANCE, WORKER_REPORT_FALLBACK_SUFFIX, WORKER_REPORTED_GUIDANCE,
};
use jcode_session_types::{StoredMessage, WakeKind};
use std::collections::{HashMap, HashSet};

const FINISHED: &str = "🐝 **Swarm await finished**";
const PENDING: &str = "🐝 **Swarm await still pending**";
const STATUSES: &str = "\nMember statuses:\n";
const REPORTS: &str = "\nRecent outputs:\n";
const FINAL_REPORT: &str = "\n\nFinal response:\n";
const REPEATED_REPORT: &str = "Same report as above.";
const LEGACY_PENDING_GUIDANCE: &str = "A swarm await you started is still pending. Check on the members, reassign or stop stuck work, and keep waiting only if it is still useful.";

pub(super) fn stored_swarm_notice(row: &StoredMessage) -> Option<&str> {
    let (Role::User, [ContentBlock::Text { text, .. }]) = (&row.role, row.content.as_ref()) else {
        return None;
    };
    let accepted = match row.display_role {
        Some(StoredDisplayRole::System) => is_swarm_notice(text),
        Some(StoredDisplayRole::AutomaticWake(kinds)) => kinds.iter().any(|kind| match kind {
            WakeKind::AwaitPending | WakeKind::AwaitResolved => is_await_notice(text),
            WakeKind::WorkerReported => worker_report(text).is_some(),
            _ => false,
        }),
        _ => false,
    };
    accepted.then_some(text)
}

pub(super) fn is_swarm_notice(text: &str) -> bool {
    is_await_notice(text) || worker_report(text).is_some()
}

fn is_await_notice(text: &str) -> bool {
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
            let text = stored_swarm_notice(row)?;
            Some(((row.timestamp, text), text))
        })
        .collect();
    if source.is_empty() {
        return;
    }
    let mut seen = HashMap::new();
    for message in messages {
        if let (Role::User, [ContentBlock::Text { text, .. }]) =
            (&message.role, message.content.as_ref())
            && let Some(&canonical) = source.get(&(message.timestamp, text.as_str()))
            && let Some(shaped) = compact_notice(canonical, &mut seen)
            && let [ContentBlock::Text { text, .. }] = message.content.as_mut()
        {
            *text = shaped;
        }
    }
}

#[derive(Default)]
struct MemberState<'a> {
    status: Option<&'a str>,
    visible_report: Option<&'a str>,
}

type ReportsSeen<'a> = HashMap<&'a str, MemberState<'a>>;

fn compact_notice<'a>(text: &'a str, seen: &mut ReportsSeen<'a>) -> Option<String> {
    if let Some((name, before, report)) = worker_report(text) {
        let (report, guidance) =
            if let Some(body) = report.strip_suffix(WORKER_REPORT_FALLBACK_SUFFIX) {
                (body.trim_end(), WORKER_REPORT_FALLBACK_SUFFIX)
            } else {
                (report, "")
            };
        if report.is_empty() {
            return None;
        }
        let member = seen.entry(name).or_default();
        let repeated = member.visible_report.replace(report) == Some(report);
        return repeated.then(|| format!("{before}{FINAL_REPORT}{REPEATED_REPORT}{guidance}"));
    }
    compact_await(text, seen)
}

fn worker_report(text: &str) -> Option<(&str, &str, &str)> {
    let (before, report) = text.split_once(FINAL_REPORT)?;
    let intro = before.lines().next()?.strip_prefix("Agent ")?;
    let name = [
        " finished their work and is ready for more.",
        " finished with status failed.",
        " stopped.",
        " crashed while working.",
        " completed their work.",
    ]
    .into_iter()
    .find_map(|suffix| intro.strip_suffix(suffix))?;
    let report = report.trim();
    (!name.is_empty() && !report.is_empty()).then_some((name, before, report))
}

fn identity_and_status(value: &str) -> Option<(&str, &str)> {
    let (label, status) = value.strip_suffix(')')?.rsplit_once(" (")?;
    (!label.is_empty() && !status.is_empty() && !status.contains(['(', ')']))
        .then_some((label, status))
}

#[derive(Clone, Copy)]
struct Member<'a> {
    name: &'a str,
    status: &'a str,
    done: bool,
}

fn compact_await<'a>(text: &'a str, seen: &mut ReportsSeen<'a>) -> Option<String> {
    let (head, reports) = text.split_once(REPORTS).unwrap_or((text, ""));
    let (leading, roster) = head.split_once(STATUSES)?;
    let (title, summary) = leading.trim_end().split_once("\n\n")?;
    let mut statuses = HashMap::new();
    let mut ordered = Vec::new();
    for line in roster.trim_end().lines() {
        let done = line.starts_with("  ✓ ");
        let row = line.strip_prefix(if done { "  ✓ " } else { "  ✗ " })?;
        let (name, status) = identity_and_status(row)?;
        if name.contains([',', ':'])
            || status.contains([',', ':'])
            || statuses.insert(name, status).is_some()
        {
            return None;
        }
        ordered.push(Member { name, status, done });
    }
    if ordered.is_empty() {
        return None;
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
    let mut output = compact_roster(title, summary, &ordered);
    let mut report_output = String::new();
    for (index, &(_, body, member, status)) in entries.iter().enumerate() {
        let end = entries
            .get(index + 1)
            .map_or(reports.len(), |entry| entry.0);
        let report = &reports[body..end];
        let previous = seen.entry(member).or_default();
        if previous.visible_report != Some(report.trim()) {
            previous.visible_report = Some(report.trim());
            report_output.push_str(member);
            report_output.push_str(":\n");
            report_output.push_str(report);
        } else if previous.status.is_some_and(|previous| previous != status) {
            report_output.push_str(member);
            report_output.push_str(": ");
            report_output.push_str(REPEATED_REPORT);
            report_output.push('\n');
        }
    }
    for (member, status) in statuses {
        seen.entry(member).or_default().status = Some(status);
    }
    if !report_output.is_empty() {
        output.push_str(REPORTS);
        output.push('\n');
        output.push_str(&report_output);
    }
    Some(output)
}

fn compact_roster(title: &str, summary: &str, roster: &[Member<'_>]) -> String {
    let done: Vec<_> = roster
        .iter()
        .filter(|member| member.done)
        .map(|member| member.name)
        .collect();
    let pending = roster
        .iter()
        .filter(|member| !member.done)
        .map(|member| format!("{} ({})", member.name, member.status))
        .collect::<Vec<_>>()
        .join(", ");
    let plural = if done.len() == 1 { "" } else { "s" };
    let done_names = done.join(", ");
    let mut output = if title == FINISHED
        && summary
            == format!(
                "Await satisfied. Matched {} member{plural}: {done_names}",
                done.len()
            ) {
        format!("{title} (matched)\n")
    } else if title == FINISHED
        && done.len() == roster.len()
        && summary
            == format!(
                "All members done. All {} members are done: {done_names}",
                done.len()
            )
    {
        format!("{title} (all done)\n")
    } else if title == FINISHED
        && !pending.is_empty()
        && summary == format!("Await incomplete. Timed out. Still waiting on: {pending}")
    {
        format!("{title} (timed out)\n")
    } else if title == PENDING
        && let Some(minutes) = pending_minutes(summary, done.len(), roster.len())
    {
        format!("{title} after {minutes} min.\n")
    } else {
        format!("{title}\n\n{summary}\n")
    };
    let mut groups = Vec::<((bool, &str), Vec<&str>)>::new();
    for member in roster {
        let key = (member.done, member.status);
        if let Some((_, names)) = groups.iter_mut().find(|(pair, _)| *pair == key) {
            names.push(member.name);
        } else {
            groups.push((key, vec![member.name]));
        }
    }
    for ((done, status), members) in groups {
        let icon = if done { '✓' } else { '✗' };
        output.push(icon);
        output.push(' ');
        output.push_str(status);
        output.push_str(": ");
        output.push_str(&members.join(", "));
        output.push('\n');
    }
    output
}

fn pending_minutes(summary: &str, done: usize, total: usize) -> Option<&str> {
    let (minutes, counts) = summary
        .strip_prefix("Await incomplete. Still waiting after ")?
        .split_once(" min: ")?;
    (!minutes.is_empty()
        && minutes.bytes().all(|byte| byte.is_ascii_digit())
        && counts == format!("{done} of {total} member(s) finished. The await keeps running."))
    .then_some(minutes)
}
