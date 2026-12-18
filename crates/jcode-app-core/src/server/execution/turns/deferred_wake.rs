use super::worker_report::{self, Settled};
use super::{
    LiveTurnInput, LiveTurnSwarmContext, idle_live_agent, requested_wake_agent, spawn_live_turn,
};
use crate::server::{ServerHandles, SessionAgents};
use crate::wake_store::{DeferredWake, directory, remove, wake_path};
use anyhow::Result;
use std::{fs, io::ErrorKind, path::PathBuf, sync::Arc, time::Duration};

/// The result of the session's own background `await_members`. The session
/// asked to be woken by it, so it is driven even with no client attached.
pub(in crate::server) fn is_requested(input: &LiveTurnInput) -> bool {
    input.display_role
        == Some(crate::session::StoredDisplayRole::AutomaticWake(
            jcode_session_types::WakeKind::AwaitResolved.into(),
        ))
}

async fn wake_agent(
    session_id: &str,
    input: &LiveTurnInput,
    sessions: &SessionAgents,
    swarm: &LiveTurnSwarmContext,
) -> Option<tokio::sync::OwnedMutexGuard<crate::agent::Agent>> {
    if is_requested(input) {
        requested_wake_agent(session_id, sessions, &swarm.members).await
    } else {
        idle_live_agent(session_id, sessions, &swarm.members).await
    }
}

pub(super) async fn run_or_defer_wake(
    session_id: &str,
    input: LiveTurnInput,
    sessions: &SessionAgents,
    swarm: LiveTurnSwarmContext,
    delivery_id: Option<String>,
) -> Result<bool> {
    let activity = crate::turn_activity::global();
    let fenced = || {
        activity.new_turns_held(session_id)
            || activity.admissions_closed()
            || !crate::server::harness_listener::federation::spawn::lease_live(session_id)
    };
    if let Some(id) = delivery_id.as_deref()
        && wake_path(id)?.try_exists()?
    {
        return Ok(true);
    }
    if !fenced() {
        if let Some(mut agent) = wake_agent(session_id, &input, sessions, &swarm).await {
            let delivered = match delivery_id.as_deref() {
                Some(id) => has_receipt(agent.iter_messages(), id)?,
                None => false,
            };
            let settled = !delivered
                && worker_report::is_report(&input)
                && worker_report::settle_live(
                    &mut agent,
                    session_id,
                    delivery_id.as_deref().unwrap_or(&crate::id::new_id("wake")),
                    &input,
                )?;
            if delivered
                || settled
                || spawn_live_turn(
                    session_id,
                    agent,
                    input.clone(),
                    swarm.clone(),
                    delivery_id.clone(),
                )
                .await
            {
                return Ok(true);
            }
        }
        // A worker report or the session's own await result must open its own
        // turn if the recipient is detached or the current turn has already
        // passed its last input drain. Other wakes may wait in the queue.
        if !fenced() && !worker_report::is_report(&input) && !is_requested(&input) {
            return Ok(false);
        }
        // A loaded session that could not be reserved is busy: it takes its
        // await result at the next safe point through the caller's
        // soft-interrupt queue. Only an unloaded session needs the deferred
        // wake, which restores it and opens the turn.
        if !fenced() && is_requested(&input) && sessions.get(session_id).await.is_some() {
            return Ok(false);
        }
    }

    let _admission = activity.admit_queue_delivery(session_id)?;
    defer_wake(session_id, input, sessions, swarm, delivery_id)?;
    Ok(true)
}

pub(in crate::server) fn defer_wake(
    session_id: &str,
    input: LiveTurnInput,
    sessions: &SessionAgents,
    swarm: LiveTurnSwarmContext,
    delivery_id: Option<String>,
) -> Result<()> {
    let id = delivery_id.unwrap_or_else(|| crate::id::new_id("wake"));
    let wake = DeferredWake {
        session_id: session_id.to_owned(),
        input,
    };
    let path = wake.persist(&id)?;
    schedule(path, wake, Arc::clone(sessions), swarm);
    Ok(())
}

pub(in crate::server) fn resume_wake(
    id: &str,
    sessions: &SessionAgents,
    swarm: LiveTurnSwarmContext,
) -> Result<()> {
    let path = wake_path(id)?;
    if let Some(wake) = crate::rollout_journal::load_json(&path)? {
        schedule(path, wake, Arc::clone(sessions), swarm);
    }
    Ok(())
}

/// A stopped session must not be woken later by work accepted before the stop.
pub(in crate::server) fn cancel_deferred_wakes(session_id: &str) -> Result<()> {
    let paths = match fs::read_dir(directory()?) {
        Ok(paths) => paths,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for path in paths {
        let path = path?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
            && crate::storage::read_json::<DeferredWake>(&path)
                .is_ok_and(|wake| wake.session_id == session_id)
        {
            remove(&path)?;
        }
    }
    Ok(())
}

pub(in crate::server) fn has_receipt<'a>(
    messages: impl Iterator<Item = &'a crate::session::StoredMessage>,
    delivery_id: &str,
) -> Result<bool> {
    for message in messages {
        if let Some(receipt) = message.id.strip_prefix("queued:")
            && serde_json::from_str::<Vec<String>>(receipt)?
                .iter()
                .any(|id| id == delivery_id)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(in crate::server) fn resume_deferred_wakes(handles: &ServerHandles) {
    let result = (|| -> Result<()> {
        let paths = match fs::read_dir(directory()?) {
            Ok(paths) => paths,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let swarm = LiveTurnSwarmContext::new(
            &handles.swarm_state.members,
            &handles.swarm_state.swarms_by_id,
            &handles.event_history,
            &handles.event_counter,
            &handles.swarm_event_tx,
        );
        for path in paths {
            let path = path?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                match crate::storage::read_json(&path) {
                    Ok(wake) => schedule(path, wake, Arc::clone(&handles.sessions), swarm.clone()),
                    Err(error) => crate::logging::error(&format!(
                        "Cannot read deferred wake {}: {error:#}",
                        path.display()
                    )),
                }
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        crate::logging::error(&format!("Cannot scan deferred wakes: {error:#}"));
    }
}

fn schedule(
    path: PathBuf,
    wake: DeferredWake,
    sessions: SessionAgents,
    swarm: LiveTurnSwarmContext,
) {
    use std::collections::HashSet;
    use std::sync::{LazyLock, Mutex};

    static ACTIVE: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);
    struct Scheduled(PathBuf);
    impl Drop for Scheduled {
        fn drop(&mut self) {
            ACTIVE
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&self.0);
        }
    }
    if !ACTIVE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(path.clone())
    {
        return;
    }
    let scheduled = Scheduled(path.clone());
    tokio::spawn(async move {
        let _scheduled = scheduled;
        if let Err(error) = deliver(path, wake, &sessions, swarm).await {
            crate::logging::error(&format!("Cannot replay deferred wake: {error:#}"));
        }
    });
}

async fn deliver(
    path: PathBuf,
    wake: DeferredWake,
    sessions: &SessionAgents,
    swarm: LiveTurnSwarmContext,
) -> Result<()> {
    let session_id = &wake.session_id;
    let delivery_id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| anyhow::anyhow!("Invalid wake path: {}", path.display()))?;
    let activity = crate::turn_activity::global();
    let decision = wake.input.display_role
        == Some(crate::session::StoredDisplayRole::AutomaticWake(
            jcode_session_types::WakeKind::DecisionAnswered.into(),
        ));
    // A busy owner takes these at the next safe point of its running turn.
    // Leaving them for a wake after that turn is what turned reports finished
    // during a long turn into a line of turns after its final answer.
    let kind = if decision {
        Some(jcode_session_types::WakeKind::DecisionAnswered)
    } else if worker_report::is_report(&wake.input) {
        Some(jcode_session_types::WakeKind::WorkerReported)
    } else {
        None
    };
    let mut queued = false;
    loop {
        activity.wait_new_turns_open(session_id).await;
        if !path.try_exists()? {
            return Ok(());
        }
        if crate::turn_activity::session_is_stopped(session_id) {
            return remove(&path);
        }
        if !activity.admissions_closed()
            && !super::super::reload_recovery::has_pending_for_session(session_id)
            && crate::server::harness_listener::federation::spawn::lease_live(session_id)
        {
            if let Some(mut agent) = wake_agent(session_id, &wake.input, sessions, &swarm).await {
                if has_receipt(agent.iter_messages(), delivery_id)? {
                    return remove(&path);
                }
                let input = if worker_report::is_report(&wake.input) {
                    match worker_report::settle_deferred(
                        &mut agent,
                        &path,
                        session_id,
                        delivery_id,
                        &wake.input,
                    )? {
                        Settled::Retired => return Ok(()),
                        Settled::Turn(input) => input,
                    }
                } else {
                    wake.input.clone()
                };
                spawn_live_turn(
                    session_id,
                    agent,
                    input,
                    swarm.clone(),
                    Some(delivery_id.to_owned()),
                )
                .await;
                queued = true;
            } else if let Some(kind) = kind
                && !queued
                && (decision || worker_report::needs_model(session_id, &wake.input))
                && crate::turn_cancel_registry::has_active_turn(session_id)
                && let Ok(_delivery) = activity.admit_queue_delivery(session_id)
                && let Some(queue) = crate::incoming_message::bound_queue(session_id)
                && let Ok(mut queue) = queue.lock()
            {
                // Reload can resume a turn whose transcript already contains the
                // answer but whose wake file had not yet been retired. The live
                // agent is locked by that turn. Check its durable transcript
                // under the queue lock before injecting another copy.
                if crate::session::session_path(session_id)?.try_exists()?
                    && has_receipt(
                        crate::session::Session::load(session_id)?.iter_messages(),
                        delivery_id,
                    )?
                {
                    return remove(&path);
                }
                enqueue_wake(&mut queue, delivery_id, &wake.input.message, kind);
                queued = true;
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

fn enqueue_wake(
    queue: &mut Vec<jcode_agent_runtime::SoftInterruptMessage>,
    delivery_id: &str,
    message: &str,
    kind: jcode_session_types::WakeKind,
) {
    if queue
        .iter()
        .any(|item| item.client_id.as_deref() == Some(delivery_id))
    {
        return;
    }
    queue.push(super::super::session_control::steering_message(
        message.to_owned(),
        Vec::new(),
        false,
        jcode_agent_runtime::SoftInterruptSource::AutomaticWake(kind),
        Some(delivery_id.to_owned()),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    const DECISION: jcode_session_types::WakeKind = jcode_session_types::WakeKind::DecisionAnswered;

    #[test]
    fn recovered_decision_reuses_the_queued_copy() {
        let _env = crate::storage::lock_test_env();
        let session_id = &crate::id::new_id("session");
        let mut queue = Vec::new();
        enqueue_wake(&mut queue, "first", "original answer", DECISION);
        enqueue_wake(&mut queue, "second", "another decision", DECISION);
        crate::soft_interrupt_store::overwrite(session_id, &queue).unwrap();
        let mut queue = crate::soft_interrupt_store::load(session_id).unwrap();
        enqueue_wake(&mut queue, "first", "recovered answer", DECISION);
        let messages: Vec<_> = queue.iter().map(|item| item.content.as_str()).collect();
        assert_eq!(messages, ["original answer", "another decision"]);
        crate::soft_interrupt_store::clear(session_id).unwrap();
    }

    #[test]
    fn stopping_a_session_discards_only_its_deferred_wakes() {
        let _guard = crate::storage::lock_test_env();
        let temp = tempfile::TempDir::new().expect("temp dir");
        let prev_home = jcode_env::var_os("JCODE_HOME");
        crate::env::set_var("JCODE_HOME", temp.path());

        for (id, session) in [("wake_a", "stopped"), ("wake_b", "running")] {
            let wake = DeferredWake {
                session_id: session.to_owned(),
                input: super::super::wake_input("continue", None),
            };
            crate::storage::write_json_secret_sidecar(&wake_path(id).unwrap(), &wake).unwrap();
        }
        cancel_deferred_wakes("stopped").unwrap();
        let stopped = wake_path("wake_a").unwrap().exists();
        let running = wake_path("wake_b").unwrap().exists();

        match prev_home {
            Some(home) => crate::env::set_var("JCODE_HOME", home),
            None => crate::env::remove_var("JCODE_HOME"),
        }
        assert!(!stopped, "the stopped session's wake must not survive");
        assert!(running, "another session's wake must survive");
    }
}
