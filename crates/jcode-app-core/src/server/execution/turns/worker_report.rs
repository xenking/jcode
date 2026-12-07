//! Whether a worker's terminal report needs the owner's model.
//!
//! The decision reads the typed [`WorkerReportMeta`], never the words a worker
//! wrote: a finished review can still say it found problems. A report with a
//! final response, an open lane, an abnormal ending or an unknown shape always
//! reaches the model. Only a status-only "ready" against a fully closed plan is
//! recorded quietly. A retry or a restart replays the same report identity, so
//! it settles against the receipt already on the transcript.

use super::LiveTurnInput;
use crate::agent::Agent;
use crate::bus::{WorkerOutcome, WorkerReportMeta};
use crate::wake_store::{DeferredWake, directory, remove};
use anyhow::Result;
use std::{fs, path::Path, sync::Mutex};

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Start a model turn.
    Turn,
    /// Keep the report in the transcript without a turn.
    Record,
}

pub(super) enum Settled {
    /// Nothing is left to deliver for this wake.
    Retired,
    Turn(LiveTurnInput),
}

pub(super) fn is_report(input: &LiveTurnInput) -> bool {
    input.display_role
        == Some(crate::session::StoredDisplayRole::AutomaticWake(
            jcode_session_types::WakeKind::WorkerReported.into(),
        ))
}

/// What the owner is doing when a report reaches it.
struct Owner {
    awaiting: bool,
    plan_closed: bool,
}

impl Owner {
    fn of(session_id: &str) -> Self {
        Self {
            awaiting: !crate::server::pending_await_members_for_session(session_id).is_empty(),
            plan_closed: crate::todo::load_todos(session_id).is_ok_and(|todos| {
                !todos.is_empty()
                    && todos
                        .iter()
                        .all(|todo| matches!(todo.status.as_str(), "completed" | "cancelled"))
            }),
        }
    }

    fn verdict(&self, meta: Option<&WorkerReportMeta>) -> Verdict {
        let status_only = meta.is_some_and(|meta| {
            meta.outcome == WorkerOutcome::Ready && !meta.has_report && !meta.lane_open
        });
        if status_only && !self.awaiting && self.plan_closed {
            Verdict::Record
        } else {
            Verdict::Turn
        }
    }
}

/// Whether the owner's model must read this report, judged from typed facts.
pub(super) fn needs_model(session_id: &str, input: &LiveTurnInput) -> bool {
    Owner::of(session_id).verdict(input.report.as_ref()) == Verdict::Turn
}

/// A report arriving at an idle owner. `true` means it needs no turn.
pub(super) fn settle_live(
    agent: &mut Agent,
    session_id: &str,
    delivery_id: &str,
    input: &LiveTurnInput,
) -> Result<bool> {
    if Owner::of(session_id).verdict(input.report.as_ref()) == Verdict::Turn {
        return Ok(false);
    }
    agent.record_worker_report(&input.message, delivery_id)?;
    Ok(true)
}

/// A queued report whose owner became idle. Every other queued report for the
/// owner that needs the model is recorded as its own transcript row first, so
/// one turn answers them all and none is merged into another's text.
pub(super) fn settle_deferred(
    agent: &mut Agent,
    path: &Path,
    session_id: &str,
    delivery_id: &str,
    input: &LiveTurnInput,
) -> Result<Settled> {
    if Owner::of(session_id).verdict(input.report.as_ref()) == Verdict::Record {
        agent.record_worker_report(&input.message, delivery_id)?;
        return remove(path).map(|()| Settled::Retired);
    }
    absorb_queued_reports(agent, path, session_id)?;
    Ok(Settled::Turn(input.clone()))
}

/// Serialised so two waiting wakes cannot each claim the other's file. A row
/// is saved with its receipt before its file is retired, so a crash replays
/// as a receipt hit, never as a second copy.
fn absorb_queued_reports(agent: &mut Agent, path: &Path, session_id: &str) -> Result<()> {
    static CLAIM: Mutex<()> = Mutex::new(());
    let _claim = CLAIM.lock().unwrap_or_else(|error| error.into_inner());
    let owner = Owner::of(session_id);
    let mut queued = Vec::new();
    for entry in fs::read_dir(directory()?)? {
        let sibling = entry?.path();
        if sibling == path || sibling.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        if let Ok(wake) = crate::storage::read_json::<DeferredWake>(&sibling)
            && wake.session_id == session_id
            && is_report(&wake.input)
            && let Some(id) = sibling.file_stem().and_then(|stem| stem.to_str())
            && owner.verdict(wake.input.report.as_ref()) == Verdict::Turn
        {
            let at = wake
                .input
                .report
                .as_ref()
                .map_or(0, |meta| meta.reported_at_ms);
            queued.push((at, id.to_owned(), sibling.clone(), wake.input.message));
        }
    }
    queued.sort();
    for (_, id, sibling, message) in queued {
        if !has_row(agent, &id) {
            agent.record_worker_report(&message, &id)?;
        }
        remove(&sibling)?;
    }
    Ok(())
}

fn has_row(agent: &Agent, delivery_id: &str) -> bool {
    let receipt = format!(
        "queued:{}",
        serde_json::to_string(&[delivery_id]).unwrap_or_default()
    );
    agent.iter_messages().any(|message| message.id == receipt)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(outcome: WorkerOutcome, has_report: bool, lane_open: bool) -> WorkerReportMeta {
        WorkerReportMeta {
            worker_session_id: "worker".into(),
            reported_at_ms: 1,
            outcome,
            has_report,
            lane_open,
        }
    }

    #[test]
    fn only_a_status_only_ready_against_a_closed_plan_is_quiet() {
        let closed = Owner {
            awaiting: false,
            plan_closed: true,
        };
        let ready = meta(WorkerOutcome::Ready, false, false);
        assert_eq!(closed.verdict(Some(&ready)), Verdict::Record);
        // A review that finished cleanly may still report problems.
        for loud in [
            meta(WorkerOutcome::Ready, true, false),
            meta(WorkerOutcome::Ready, false, true),
            meta(WorkerOutcome::Failed, false, false),
            meta(WorkerOutcome::Crashed, false, false),
            meta(WorkerOutcome::Stopped, false, false),
        ] {
            assert_eq!(closed.verdict(Some(&loud)), Verdict::Turn, "{loud:?}");
        }
        assert_eq!(closed.verdict(None), Verdict::Turn);
        for owner in [
            Owner {
                awaiting: true,
                plan_closed: true,
            },
            Owner {
                awaiting: false,
                plan_closed: false,
            },
        ] {
            assert_eq!(owner.verdict(Some(&ready)), Verdict::Turn);
        }
    }
}
