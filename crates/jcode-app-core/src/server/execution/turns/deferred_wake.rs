use super::{LiveTurnInput, LiveTurnSwarmContext, idle_live_agent, spawn_live_turn};
use crate::server::{ServerHandles, SessionAgents};
use crate::wake_store::{directory, remove};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{fs, io::ErrorKind, path::PathBuf, sync::Arc, time::Duration};

#[derive(Serialize, Deserialize)]
struct DeferredWake {
    session_id: String,
    input: LiveTurnInput,
}

pub(super) async fn run_or_defer_wake(
    session_id: &str,
    input: LiveTurnInput,
    sessions: &SessionAgents,
    swarm: LiveTurnSwarmContext,
    delivery_id: Option<String>,
) -> Result<bool> {
    let activity = crate::turn_activity::global();
    let fenced = || activity.new_turns_held(session_id) || activity.admissions_closed();
    if let Some(id) = delivery_id.as_deref()
        && wake_path(id)?.try_exists()?
    {
        return Ok(true);
    }
    if !fenced() {
        if let Some(agent) = idle_live_agent(session_id, sessions, &swarm.members).await {
            let delivered = match delivery_id.as_deref() {
                Some(id) => has_receipt(&agent, id)?,
                None => false,
            };
            if delivered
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
        if !fenced() {
            return Ok(false);
        }
    }

    defer_wake(session_id, input, sessions, swarm, delivery_id)?;
    Ok(true)
}

pub(super) fn defer_wake(
    session_id: &str,
    input: LiveTurnInput,
    sessions: &SessionAgents,
    swarm: LiveTurnSwarmContext,
    delivery_id: Option<String>,
) -> Result<()> {
    let id = delivery_id.unwrap_or_else(|| crate::id::new_id("wake"));
    let (path, wake) = store(session_id, input, &id)?;
    schedule(path, wake, Arc::clone(sessions), swarm);
    Ok(())
}

pub(super) fn persist(session_id: &str, input: LiveTurnInput, id: &str) -> Result<()> {
    store(session_id, input, id).map(|_| ())
}

fn store(session_id: &str, input: LiveTurnInput, id: &str) -> Result<(PathBuf, DeferredWake)> {
    let _delivery = crate::turn_activity::global().admit_queue_delivery(session_id)?;
    let wake = DeferredWake {
        session_id: session_id.to_owned(),
        input,
    };
    let path = wake_path(id)?;
    crate::storage::write_json_secret_sidecar(&path, &wake)?;
    Ok((path, wake))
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

fn wake_path(id: &str) -> Result<PathBuf> {
    anyhow::ensure!(
        id.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')),
        "invalid wake identifier"
    );
    Ok(directory()?.join(format!("{id}.json")))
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

fn has_receipt(agent: &crate::agent::Agent, delivery_id: &str) -> Result<bool> {
    for message in agent.iter_messages() {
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
        {
            if let Some(agent) = idle_live_agent(session_id, sessions, &swarm.members).await {
                if has_receipt(&agent, delivery_id)? {
                    return remove(&path);
                }
                spawn_live_turn(
                    session_id,
                    agent,
                    wake.input.clone(),
                    swarm.clone(),
                    Some(delivery_id.to_owned()),
                )
                .await;
                queued = true;
            } else if decision
                && !queued
                && crate::turn_cancel_registry::has_active_turn(session_id)
                && let Ok(_delivery) = activity.admit_queue_delivery(session_id)
                && let Some(queue) = crate::incoming_message::bound_queue(session_id)
                && let Ok(mut queue) = queue.lock()
            {
                queue.push(super::super::session_control::steering_message(
                    wake.input.message.clone(),
                    Vec::new(),
                    false,
                    jcode_agent_runtime::SoftInterruptSource::AutomaticWake(
                        jcode_session_types::WakeKind::DecisionAnswered,
                    ),
                    Some(delivery_id.to_owned()),
                ));
                queued = true;
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopping_a_session_discards_only_its_deferred_wakes() {
        let _guard = crate::storage::lock_test_env();
        let temp = tempfile::TempDir::new().expect("temp dir");
        let prev_home = std::env::var_os("JCODE_HOME");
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
