use super::*;
use crate::server::reload_recovery::{self, ReloadRecoveryRole, ReloadRecoveryStatus};

/// What a daemon leaves behind when it is ended while a worker is mid-tool: a
/// saved transcript whose last turn needs continuing, a swarm snapshot that
/// says "running", and the intent its SIGTERM handler recorded.
fn leave_running_worker_behind(reload_id: &str) -> Result<String> {
    let mut worker = crate::session::Session::create(None, Some("killed worker".to_string()));
    worker.add_message(
        Role::User,
        vec![crate::message::ContentBlock::ToolResult {
            tool_use_id: "tool_bash".to_string(),
            content: "[Tool 'bash' interrupted by server reload after 0.2s]".to_string(),
            is_error: Some(true),
        }],
    );
    worker.save()?;
    let swarm_id = "swarm-cold-start";
    persist_swarm_state_snapshot(
        swarm_id,
        None,
        None,
        &[persisted_headless_member(
            worker.id(),
            swarm_id,
            "running",
            "bash tool",
        )],
    );
    reload_recovery::persist_intent(
        reload_id,
        worker.id(),
        ReloadRecoveryRole::Headless,
        crate::tool::selfdev::ReloadRecoveryDirective {
            reconnect_notice: None,
            continuation_message: "continue".into(),
        },
        "headless session running during shutdown",
    )?;
    Ok(worker.id().to_string())
}

async fn assert_not_resumed(server: &Server, session_id: &str) -> Result<()> {
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !server.handles.sessions.contains(session_id).await,
        "a start that follows an owner stop must not start a turn by itself"
    );
    let record = reload_recovery::peek_for_session(session_id)?.expect("record");
    assert_eq!(record.status, ReloadRecoveryStatus::Cancelled);
    let members = server.handles.swarm_state.members.read().await;
    assert_eq!(members[session_id].status, "stopped");
    Ok(())
}

/// An owner stop, or a kill the owner asked for, ends turns for good even
/// though the daemon's SIGTERM handler recorded them first.
#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "test intentionally serializes process-wide JCODE_HOME/env state across async recovery assertions"
)]
async fn cold_start_after_an_owner_stop_does_not_resume_turns() -> Result<()> {
    let _storage_guard = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _env = configure_test_env(&temp);
    let provider = Arc::new(StreamingMockProvider::default());
    provider.queue_response(vec![
        StreamEvent::TextDelta("resumed by itself".to_string()),
        StreamEvent::MessageEnd { stop_reason: None },
    ]);
    let socket = crate::server::socket_path();
    let stopped_daemon = u32::MAX;
    let id = crate::server::owner_stop::shutdown_id(&socket, stopped_daemon);
    let worker = leave_running_worker_behind(&id)?;
    crate::server::owner_stop::record(&socket, stopped_daemon, "jcode server stop")?;

    let other = Server::new_with_paths(
        provider.clone(),
        socket.with_extension("other.sock"),
        socket.with_extension("other.debug.sock"),
    );
    assert!(
        other
            .recover_headless_sessions_on_startup()
            .await
            .tasks
            .is_empty()
    );
    assert!(!other.handles.sessions.contains(&worker).await);
    assert!(crate::server::owner_stop::peek(&socket)?.is_some());
    assert!(reload_recovery::has_pending_for_session(&worker));

    let server = Server::new(provider);
    server.recover_headless_sessions_on_startup().await;
    assert_not_resumed(&server, &worker).await?;
    assert_eq!(
        crate::server::owner_stop::peek(&socket)?,
        None,
        "the start that honoured the stop consumes it"
    );
    Ok(())
}

/// A daemon ended by something other than its owner (logout, OS force-quit)
/// comes back and continues its recorded turns with no client attached.
#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "test intentionally serializes process-wide JCODE_HOME/env state across async recovery assertions"
)]
async fn cold_start_after_an_external_kill_resumes_recorded_turns() -> Result<()> {
    let _storage_guard = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _env = configure_test_env(&temp);
    let provider = Arc::new(StreamingMockProvider::default());
    provider.queue_response(vec![
        StreamEvent::TextDelta("resumed by itself".to_string()),
        StreamEvent::MessageEnd { stop_reason: None },
    ]);
    let socket = crate::server::socket_path();
    let id = crate::server::owner_stop::shutdown_id(&socket, u32::MAX);
    let worker = leave_running_worker_behind(&id)?;

    let server = Server::new(provider);
    server.recover_headless_sessions_on_startup().await;
    timeout(Duration::from_secs(5), async {
        loop {
            let agent = server.handles.sessions.get(&worker).await;
            if let Some(agent) = agent
                && agent.lock().await.iter_messages().any(|message| {
                    message.role == Role::Assistant
                        && message.content_preview().contains("resumed by itself")
                })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("a worker the killed daemon recorded must continue");
    let members = server.handles.swarm_state.members.read().await;
    assert_ne!(members[&worker].status, "stopped");
    Ok(())
}

/// `jcode server reload` waits 30s for the handoff and then reads the reload
/// marker one last time. A reload whose drain outlasts that wait must still
/// mark the next start as a reload; if the read deletes the marker the start
/// looks cold and cancels every turn the reload recorded.
#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "test intentionally serializes process-wide JCODE_HOME/env state across async recovery assertions"
)]
async fn a_reload_marker_older_than_a_short_reader_still_resumes_recorded_turns() -> Result<()> {
    let _storage_guard = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _env = configure_test_env(&temp);
    let provider = Arc::new(StreamingMockProvider::default());
    provider.queue_response(vec![
        StreamEvent::TextDelta("resumed after the slow reload".to_string()),
        StreamEvent::MessageEnd { stop_reason: None },
    ]);
    let reload_id = "reload-with-a-long-drain";
    let worker = leave_running_worker_behind(reload_id)?;
    crate::server::write_reload_state(
        reload_id,
        "test",
        crate::server::ReloadPhase::Starting,
        None,
    );
    std::fs::OpenOptions::new()
        .write(true)
        .open(crate::server::reload_marker_path())?
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(40))?;
    assert!(
        crate::server::recent_reload_state(Duration::from_secs(30)).is_none(),
        "a 30s reader must not treat a 40s old marker as recent"
    );

    let server = Server::new(provider);
    server.recover_headless_sessions_on_startup().await;
    timeout(Duration::from_secs(5), async {
        loop {
            let agent = server.handles.sessions.get(&worker).await;
            if let Some(agent) = agent
                && agent.lock().await.iter_messages().any(|message| {
                    message.role == Role::Assistant
                        && message
                            .content_preview()
                            .contains("resumed after the slow reload")
                })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("a turn recorded by a slow reload must continue after the exec");
    assert_ne!(
        reload_recovery::peek_for_session(&worker)?
            .expect("record")
            .status,
        ReloadRecoveryStatus::Cancelled
    );
    Ok(())
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "isolates process-wide JCODE_HOME"
)]
async fn cold_start_after_an_external_kill_never_resumes_a_stopped_session() -> Result<()> {
    let _storage_guard = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _env = configure_test_env(&temp);
    let id = crate::server::owner_stop::shutdown_id(&crate::server::socket_path(), u32::MAX);
    let worker = leave_running_worker_behind(&id)?;
    drop(crate::turn_activity::global().stop(&worker)?);

    let server = Server::new(Arc::new(StreamingMockProvider::default()));
    assert!(
        server
            .recover_headless_sessions_on_startup()
            .await
            .tasks
            .is_empty()
    );
    assert_not_resumed(&server, &worker).await
}

/// Only SIGTERM shutdown intents survive a start with no owner stop. A reload
/// intent left by a daemon that then crashed, and a worker that was running
/// without any intent, are still ended.
#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "test intentionally serializes process-wide JCODE_HOME/env state across async recovery assertions"
)]
async fn cold_start_without_a_shutdown_intent_does_not_resume_turns() -> Result<()> {
    let _storage_guard = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _env = configure_test_env(&temp);
    let provider = Arc::new(StreamingMockProvider::default());
    provider.queue_response(vec![
        StreamEvent::TextDelta("resumed by itself".to_string()),
        StreamEvent::MessageEnd { stop_reason: None },
    ]);
    let worker = leave_running_worker_behind("reload-that-never-exec-ed")?;

    let server = Server::new(provider);
    server.recover_headless_sessions_on_startup().await;
    assert_not_resumed(&server, &worker).await?;
    Ok(())
}
