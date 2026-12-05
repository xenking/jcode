use super::{LiveTurnInput, LiveTurnSwarmContext, idle_live_agent, spawn_live_turn};
use crate::server::{ServerHandles, SessionAgents};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{fs, io::ErrorKind, path::PathBuf, sync::Arc, time::Duration};

#[derive(Serialize, Deserialize)]
struct DeferredWake {
    session_id: String,
    input: LiveTurnInput,
}

fn directory() -> Result<PathBuf> {
    Ok(crate::storage::jcode_dir()?.join("deferred-wakes"))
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
    let (path, wake) = {
        let _delivery = crate::turn_activity::global().admit_queue_delivery(session_id)?;
        let wake = DeferredWake {
            session_id: session_id.to_owned(),
            input,
        };
        let id = delivery_id.unwrap_or_else(|| crate::id::new_id("wake"));
        let path = wake_path(&id)?;
        crate::storage::write_json_secret_sidecar(&path, &wake)?;
        (path, wake)
    };
    schedule(path, wake, Arc::clone(sessions), swarm);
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

fn remove(path: &std::path::Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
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
    let receipt = format!("queued:{}", serde_json::to_string(&[delivery_id])?);
    Ok(agent.iter_messages().any(|message| message.id == receipt))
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
    tokio::spawn(async move {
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
    loop {
        activity.wait_new_turns_open(session_id).await;
        if !path.try_exists()? {
            return Ok(());
        }
        if crate::turn_activity::session_is_stopped(session_id) {
            return remove(&path);
        }
        if !super::super::reload_recovery::has_pending_for_session(session_id)
            && let Some(agent) = idle_live_agent(session_id, sessions, &swarm.members).await
        {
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
