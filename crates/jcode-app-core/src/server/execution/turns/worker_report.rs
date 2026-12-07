//! Whether a worker's completion report needs the owner's model.
//!
//! A report is news only while the owner still has work to steer. Once the
//! owner's plan is fully closed, a report is recorded for the transcript and
//! costs no turn. Failures, unfinished lanes and an active await always wake.

use super::LiveTurnInput;
use crate::agent::Agent;
use crate::session::{StoredDisplayRole, StoredMessage};
use crate::wake_store::{DeferredWake, directory, remove};
use anyhow::Result;
use jcode_session_types::WakeKind;
use std::{fs, path::Path, sync::Mutex};

pub(super) const SEPARATOR: &str = "\n\n---\n\n";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Start or join a model turn.
    Turn,
    /// Keep the report in the transcript, no model turn.
    Record,
    /// The transcript already holds this exact report.
    Drop,
}

pub(super) enum Settled {
    /// Nothing is left to deliver for this wake.
    Retired,
    Turn(LiveTurnInput),
}

/// A report arriving at an idle owner. `true` means it needs no turn.
pub(super) fn settle_live(
    agent: &mut Agent,
    session_id: &str,
    delivery_id: &str,
    input: &LiveTurnInput,
) -> Result<bool> {
    match verdict(session_id, agent.iter_messages(), &input.message) {
        Verdict::Turn => Ok(false),
        Verdict::Drop => Ok(true),
        Verdict::Record => {
            agent.record_worker_report(&input.message, delivery_id)?;
            Ok(true)
        }
    }
}

/// A queued report whose owner became idle. Reports that need the model join
/// every other queued report that does, so one wake answers them all. Reports
/// that do not stay separate rows and never start a turn.
pub(super) fn settle_deferred(
    agent: &mut Agent,
    path: &Path,
    session_id: &str,
    delivery_id: &str,
    input: &LiveTurnInput,
) -> Result<Settled> {
    match verdict(session_id, agent.iter_messages(), &input.message) {
        Verdict::Drop => remove(path).map(|()| Settled::Retired),
        Verdict::Record => {
            agent.record_worker_report(&input.message, delivery_id)?;
            remove(path).map(|()| Settled::Retired)
        }
        Verdict::Turn => Ok(coalesce(path, session_id, agent)?.map_or(Settled::Retired, Settled::Turn)),
    }
}

/// Serialised so two waiting wakes cannot each claim the other's file. The
/// merged text is persisted before siblings are retired, so a crash keeps
/// every report.
fn coalesce(path: &Path, session_id: &str, agent: &Agent) -> Result<Option<LiveTurnInput>> {
    static CLAIM: Mutex<()> = Mutex::new(());
    let _claim = CLAIM.lock().unwrap_or_else(|error| error.into_inner());
    if !path.try_exists()? {
        return Ok(None);
    }
    let mut own: DeferredWake = crate::storage::read_json(path)?;
    let mut siblings = Vec::new();
    for entry in fs::read_dir(directory()?)? {
        let sibling = entry?.path();
        if sibling == path || sibling.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        if let Ok(wake) = crate::storage::read_json::<DeferredWake>(&sibling)
            && wake.session_id == session_id
            && is_report(&wake.input)
            && verdict(session_id, agent.iter_messages(), &wake.input.message) == Verdict::Turn
        {
            siblings.push((sibling, wake.input.message));
        }
    }
    if siblings.is_empty() {
        return Ok(Some(own.input));
    }
    siblings.sort();
    let mut reports = vec![own.input.message.clone()];
    for (_, message) in &siblings {
        if !reports.contains(message) {
            reports.push(message.clone());
        }
    }
    own.input.message = reports.join(SEPARATOR);
    crate::storage::write_json_secret_sidecar(path, &own)?;
    for (sibling, _) in &siblings {
        remove(sibling)?;
    }
    Ok(Some(own.input))
}

pub(super) fn is_report(input: &LiveTurnInput) -> bool {
    input.display_role == Some(StoredDisplayRole::AutomaticWake(WakeKind::WorkerReported.into()))
}

pub(super) fn verdict<'a>(
    session_id: &str,
    mut transcript: impl Iterator<Item = &'a StoredMessage>,
    report: &str,
) -> Verdict {
    if !crate::server::pending_await_members_for_session(session_id).is_empty() {
        return Verdict::Turn;
    }
    if transcript.any(|message| holds_report(message, report)) {
        return Verdict::Drop;
    }
    if needs_turn(session_id, report) {
        Verdict::Turn
    } else {
        Verdict::Record
    }
}

/// Reports folded into one stored wake are matched part by part, and only on
/// rows that were stored as worker reports.
fn holds_report(message: &StoredMessage, report: &str) -> bool {
    matches!(
        message.display_role,
        Some(StoredDisplayRole::AutomaticWake(kinds))
            if kinds.iter().any(|kind| kind == WakeKind::WorkerReported)
    ) && message.content.iter().any(|block| {
        matches!(block, crate::message::ContentBlock::Text { text, .. }
            if text.split(SEPARATOR).any(|part| part == report))
    })
}

/// Conservative: only a recognised, healthy, fully finished report against a
/// non-empty, fully closed plan skips the model.
pub(super) fn needs_turn(session_id: &str, report: &str) -> bool {
    !healthy_intro(report)
        || lane_unfinished(report)
        || crate::todo::load_todos(session_id).map_or(true, |todos| {
            todos.is_empty()
                || todos
                    .iter()
                    .any(|todo| !matches!(todo.status.as_str(), "completed" | "cancelled"))
        })
}

fn healthy_intro(report: &str) -> bool {
    let intro = report.lines().next().unwrap_or_default();
    intro.starts_with("Agent ")
        && [
            " finished their work and is ready for more.",
            " completed their work.",
        ]
        .iter()
        .any(|suffix| intro.ends_with(suffix))
}

fn lane_unfinished(report: &str) -> bool {
    let plan = report
        .split("\n\nFinal response:\n")
        .next()
        .unwrap_or(report);
    plan.lines().any(|line| {
        let line = line.trim_start();
        (line.starts_with("- [")
            && !line.starts_with("- [completed] ")
            && !line.starts_with("- [cancelled] "))
            || counts_unfinished(line)
    })
}

fn counts_unfinished(line: &str) -> bool {
    let words: Vec<&str> = line.split_whitespace().collect();
    words.windows(2).any(|pair| {
        pair[1].trim_end_matches([',', ':']) == "completed"
            && pair[0].split_once('/').is_some_and(|(done, total)| {
                matches!(
                    (done.parse::<u32>(), total.parse::<u32>()),
                    (Ok(done), Ok(total)) if done < total
                )
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_finished_healthy_lane_is_quiet() {
        let report =
            |intro: &str, plan: &str| format!("{intro}\n\nLane plan:\n{plan}\n\nFinal response:\nok");
        let ready = "Agent fox finished their work and is ready for more.";
        assert!(!healthy_intro("") && healthy_intro(ready));
        assert!(!lane_unfinished(&report(ready, "Phase 1 · Lane: 3/3 completed")));
        assert!(lane_unfinished(&report(ready, "Phase 1 · Lane: 2/3 completed")));
        assert!(lane_unfinished(&report(ready, "- [in_progress] Fix it")));
        assert!(!healthy_intro("Agent fox crashed while working."));
        assert!(!healthy_intro("Worker finished parser tests."));
    }
}
