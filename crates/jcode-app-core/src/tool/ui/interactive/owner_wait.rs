use super::{AskFailure, AskKind, Entry, Pending, state};
use crate::bus::{Bus, BusEvent};
use chrono::{DateTime, SecondsFormat, Utc};
use std::time::Duration;
use tokio::time::Instant;

const NOTICE_DELAY: Duration = Duration::from_secs(30);

pub(super) struct Wait {
    requester: String,
    request_id: String,
    kind: AskKind,
    started: Instant,
    since: DateTime<Utc>,
}

impl Wait {
    fn log(&self, event: &str) {
        crate::logging::info(&format!(
            "OWNER_WAIT event={event} session={} kind={:?} request_id={} duration_ms={}",
            self.requester,
            self.kind,
            self.request_id,
            self.started.elapsed().as_millis(),
        ));
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        self.log("ended");
    }
}

pub(super) fn begin(entry: &Entry, requester: &str) -> Result<(), AskFailure> {
    let mut state = state();
    let Some(pending) = state.pending.get_mut(&entry.request_id).filter(|pending| {
        pending.generation == entry.generation
            && !pending.chain.is_empty()
            && pending.owner_wait.is_none()
    }) else {
        return Ok(());
    };
    if crate::turn_activity::session_is_stopped(requester) {
        return Err(AskFailure::Withdrawn);
    }
    let wait = Wait {
        requester: pending.requester.clone(),
        request_id: pending.request_id.clone(),
        kind: pending.kind,
        started: Instant::now(),
        since: Utc::now(),
    };
    wait.log("started");
    if let Some(session_id) = pending
        .chain
        .first()
        .filter(|session_id| pending.visible_to_coordinator(session_id))
    {
        let deadline = wait.started + NOTICE_DELAY;
        let closed = pending.closed.clone();
        let event = BusEvent::SwarmOwnerAskOpened {
            session_id: session_id.clone(),
            worker_session_id: wait.requester.clone(),
            request_id: wait.request_id.clone(),
        };
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = closed.cancelled() => {}
                _ = tokio::time::sleep_until(deadline) => Bus::global().publish(event),
            }
        });
    }
    pending.owner_wait = Some(wait);
    Ok(())
}

pub(crate) fn is_waiting_on_owner(worker: &str) -> bool {
    state()
        .pending
        .values()
        .any(|pending| pending.requester == worker && pending.owner_wait.is_some())
}

pub(crate) struct OwnerWaitStatus {
    pub detail: String,
    pub age_secs: u64,
}

pub(crate) fn owner_wait_status(worker: &str, coordinator: &str) -> Option<OwnerWaitStatus> {
    let state = state();
    let (pending, wait) = state
        .pending
        .values()
        .filter(|pending| {
            pending.requester == worker && pending.visible_to_coordinator(coordinator)
        })
        .filter_map(|pending| Some((pending, pending.owner_wait.as_ref()?)))
        .min_by_key(|(pending, _)| pending.generation)?;
    let action = if pending.kind.is_question() {
        "answer"
    } else {
        "approval"
    };
    Some(OwnerWaitStatus {
        detail: format!(
            "Waiting for owner {action} on {} since {}",
            subject(pending),
            wait.since.to_rfc3339_opts(SecondsFormat::Secs, true),
        ),
        age_secs: wait.started.elapsed().as_secs(),
    })
}

pub(crate) fn owner_wait_notice(
    worker: &str,
    coordinator: &str,
    request_id: &str,
) -> Option<String> {
    let state = state();
    let pending = state.pending.get(request_id).filter(|pending| {
        pending.requester == worker
            && pending.owner_wait.is_some()
            && pending.chain.first().is_some_and(|id| id == coordinator)
            && pending.visible_to_coordinator(coordinator)
    })?;
    let actor = one_line(&pending.worker);
    let subject = subject(pending);
    let action = if pending.kind.is_question() {
        "answer"
    } else {
        "approve"
    };
    Some(format!(
        "Worker {actor} ({worker}) is waiting for the owner: {subject}. \
         Only the owner can {action} this card. See ask action=list ({request_id})."
    ))
}

fn subject(pending: &Pending) -> String {
    let Some(question) = pending.questions.first() else {
        return "an owner form".into();
    };
    if let Some(approval) = &question.approval {
        if pending.kind == AskKind::HookApproval
            && let Some(command) = approval.arguments.get("command").and_then(|v| v.as_str())
        {
            return one_line(command);
        }
        return one_line(&format!("{}/{}", approval.server, approval.tool));
    }
    one_line(&question.question)
}

fn one_line(text: &str) -> String {
    let mut chars = text
        .split_whitespace()
        .flat_map(|word| std::iter::once(' ').chain(word.chars()))
        .skip(1)
        .filter(|c| !c.is_control());
    let mut summary: String = chars.by_ref().take(120).collect();
    if chars.next().is_some() {
        summary.push('…');
    }
    summary
}
