use super::*;
use std::os::unix::fs::PermissionsExt;

fn reserve_upgrade(
    path: PathBuf,
    metadata: FileIdentity,
    version: &str,
    current: &str,
    gate: &ActivityGate,
) -> Result<UpgradeDecision> {
    super::reserve_upgrade(
        path,
        metadata,
        version,
        current,
        gate,
        &crate::turn_activity::ActivityRegistry::default(),
    )
}

#[test]
fn admitted_lease_without_runtime_or_streaming_blocks_idle_upgrade() {
    let (_dir, path, metadata) = candidate();
    let gate = ActivityGate::default();
    let activity = crate::turn_activity::ActivityRegistry::default();
    let admitted = activity.admit("not-yet-executing").unwrap();
    assert!(matches!(
        super::reserve_upgrade(
            path.clone(),
            metadata.clone(),
            "2.0.0",
            "1.0.0",
            &gate,
            &activity
        )
        .unwrap(),
        UpgradeDecision::Busy
    ));
    drop(admitted);
    let UpgradeDecision::Ready(prepared) =
        super::reserve_upgrade(path, metadata, "2.0.0", "1.0.0", &gate, &activity).unwrap()
    else {
        panic!("idle upgrade must be reserved");
    };
    assert!(activity.admit("racing-turn").is_err());
    drop(prepared);
    assert!(activity.admit("racing-turn").is_ok());
}

#[test]
fn late_execution_fact_defers_exec_without_dropping_delivery_fence() {
    let (_dir, path, metadata) = candidate();
    let activity = crate::turn_activity::ActivityRegistry::default();
    let gate = ActivityGate::default();
    let UpgradeDecision::Ready(prepared) =
        super::reserve_upgrade(path, metadata, "2.0.0", "1.0.0", &gate, &activity).unwrap()
    else {
        panic!("idle upgrade must be reserved");
    };
    let late = activity.executing("accepted-before-fence");
    let mut command = std::process::Command::new("/jcode-test-missing-runtime/no-exec");
    let error = replace_after_delivery_checkpoint(&mut command, 0, &prepared).unwrap_err();
    assert!(
        error.to_string().contains("accepted-before-fence"),
        "{error}"
    );
    drop(late);
    drop(prepared);
}

#[test]
fn packaged_checkpoint_only_covers_existing_messages_on_our_own_idle_exec() {
    use crate::server::{ReloadPhase, ReloadState};
    let now = chrono::Utc::now();
    let owned = ["attached".to_string()];
    let marker = ReloadState {
        pid: std::process::id(),
        phase: ReloadPhase::Starting,
        request_id: crate::id::new_id("packaged_upgrade"),
        hash: "packaged".into(),
        timestamp: now.to_rfc3339(),
        detail: None,
    };
    let capture = |state: &ReloadState| IdleCheckpoint::capture(state, &owned, now);
    let checkpoint = capture(&marker).unwrap();
    let prior = Some(now - chrono::Duration::minutes(5));
    assert!(checkpoint.covers("attached", prior));
    assert!(!checkpoint.covers("unrelated", prior));
    assert!(!checkpoint.covers("attached", None));
    assert!(!checkpoint.covers("attached", Some(now + chrono::Duration::seconds(1))));
    for ineligible in [
        ReloadState {
            timestamp: "invalid".into(),
            ..marker.clone()
        },
        ReloadState {
            pid: 0,
            ..marker.clone()
        },
        ReloadState {
            phase: ReloadPhase::Failed,
            ..marker.clone()
        },
        ReloadState {
            phase: ReloadPhase::SocketReady,
            ..marker.clone()
        },
        ReloadState {
            hash: "ordinary".into(),
            ..marker.clone()
        },
        ReloadState {
            request_id: "reload".into(),
            ..marker.clone()
        },
        ReloadState {
            timestamp: (now - chrono::Duration::seconds(61)).to_rfc3339(),
            ..marker.clone()
        },
        ReloadState {
            timestamp: (now + chrono::Duration::seconds(1)).to_rfc3339(),
            ..marker.clone()
        },
        ReloadState {
            timestamp: "invalid".into(),
            ..marker
        },
    ] {
        assert!(capture(&ineligible).is_none(), "{ineligible:?}");
    }
}

struct TestHome(Option<std::ffi::OsString>, tempfile::TempDir);
impl TestHome {
    fn new() -> Self {
        let old = jcode_env::var_os("JCODE_HOME");
        let dir = tempfile::tempdir().unwrap();
        crate::env::set_var("JCODE_HOME", dir.path());
        Self(old, dir)
    }
}
impl Drop for TestHome {
    fn drop(&mut self) {
        match self.0.take() {
            Some(old) => crate::env::set_var("JCODE_HOME", old),
            None => crate::env::remove_var("JCODE_HOME"),
        }
    }
}

struct IdleProvider;
#[async_trait::async_trait]
impl crate::provider::Provider for IdleProvider {
    async fn complete(
        &self,
        _: &[crate::message::Message],
        _: &[crate::message::ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<crate::provider::EventStream> {
        bail!("checkpoint must never invoke a provider")
    }
    fn name(&self) -> &str {
        "mock"
    }
    fn fork(&self) -> Arc<dyn crate::provider::Provider> {
        Arc::new(Self)
    }
}

fn idle_agent() -> crate::agent::Agent {
    crate::agent::Agent::new(Arc::new(IdleProvider), crate::tool::Registry::empty())
}

#[test]
fn checkpoint_preserves_blank_session_ids_overrides_and_queued_input() {
    let _env = crate::storage::lock_test_env();
    let _home = TestHome::new();
    let mut blank = idle_agent();
    let blank_id = blank.session_id().to_string();
    blank.checkpoint_idle_runtime_upgrade().unwrap();
    assert_eq!(
        crate::session::Session::load(&blank_id).unwrap().id(),
        blank_id
    );

    let mut configured = idle_agent();
    configured.set_system_prompt("Keep this custom prompt after runtime reconnect");
    configured
        .set_subagent_model(Some("test-model".into()))
        .unwrap();
    let queue = configured.soft_interrupt_queue();
    queue
        .lock()
        .unwrap()
        .push(jcode_agent_runtime::SoftInterruptMessage {
            author: None,
            attachments: Vec::new(),
            active_skill: None,
            system_reminder: None,
            content: "accepted follow-up".into(),
            images: Vec::new(),
            urgent: false,
            source: jcode_agent_runtime::SoftInterruptSource::User,
            mode: jcode_agent_runtime::QueuedMessageMode::Steer,
            client_id: Some("follow-up-7".into()),
            editing_by: Some("detached-editor".into()),
        });
    configured.checkpoint_idle_runtime_upgrade().unwrap();
    let restored = crate::session::Session::load(configured.session_id()).unwrap();
    assert_eq!(
        restored.system_prompt(),
        Some("Keep this custom prompt after runtime reconnect")
    );
    assert_eq!(restored.subagent_model(), Some("test-model"));
    let pending = crate::soft_interrupt_store::load(configured.session_id()).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].client_id.as_deref(), Some("follow-up-7"));
    assert!(pending[0].editing_by.is_none());
    assert!(
        !pending[0].starts_after_stop(),
        "unknown outcome must stay held across upgrades"
    );
    crate::server::SessionControlHandle::checkpoint_after_yield(
        configured.session_id(),
        &queue.lock().unwrap(),
    )
    .unwrap();
    let armed = crate::soft_interrupt_store::load(configured.session_id()).unwrap();
    assert!(armed[0].starts_after_stop());
    // The original daemon may continue if the checkpoint is aborted.
    assert!(!queue.lock().unwrap()[0].urgent);
}

#[test]
fn checkpoint_refuses_queue_write_failure_instead_of_losing_accepted_input() {
    let _env = crate::storage::lock_test_env();
    let home = TestHome::new();
    let mut agent = idle_agent();
    agent
        .soft_interrupt_queue()
        .lock()
        .unwrap()
        .push(jcode_agent_runtime::SoftInterruptMessage {
            author: None,
            attachments: Vec::new(),
            active_skill: None,
            system_reminder: None,
            content: "never lose this input".into(),
            images: Vec::new(),
            urgent: false,
            source: jcode_agent_runtime::SoftInterruptSource::User,
            mode: jcode_agent_runtime::QueuedMessageMode::Steer,
            client_id: None,
            editing_by: None,
        });
    std::fs::write(
        home.1.path().join("pending-soft-interrupts"),
        "not a directory",
    )
    .unwrap();
    assert!(agent.checkpoint_idle_runtime_upgrade().is_err());
    assert_eq!(agent.soft_interrupt_queue().lock().unwrap().len(), 1);
}

#[test]
fn busy_agent_checkpoint_never_waits_and_idle_index_stays_reserved() -> Result<()> {
    use crate::tool::sdk;

    const CHILD: &str = "JCODE_TEST_RUNTIME_CHECKPOINT_CHILD";
    if jcode_env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir()?;
        let output = jcode_env::command(std::env::current_exe()?)
            .args([
                "--exact",
                "server::runtime_upgrade::tests::busy_agent_checkpoint_never_waits_and_idle_index_stays_reserved",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("HOME", home.path())
            .env("JCODE_HOME", home.path())
            .env("JCODE_RUNTIME_DIR", home.path().join("runtime"))
            .env("JCODE_TEST_SESSION", "1")
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    let _env = crate::storage::lock_test_env();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let _home = TestHome::new();
            let agent = Arc::new(Mutex::new(idle_agent()));
            let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
                std::collections::HashMap::from([("idle".into(), agent.clone())]),
            ));
            let busy = agent.lock().await;
            assert!(matches!(
                checkpoint_sessions(&sessions),
                Err(error) if error.to_string().contains("a session is busy")
            ));
            drop(busy);
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            sdk::configure(
                "idle",
                "checkpoint-owner",
                crate::protocol::SessionToolConfig {
                    disabled: vec!["bash".into()],
                    system_prompt_append: Some("temporary".into()),
                    ..Default::default()
                },
                tx,
            )?;
            sdk::release_other_sessions("checkpoint-owner", "other");
            let overlay = sdk::config("idle").expect("the tool restriction must survive");
            assert_eq!(overlay.disabled, ["bash"]);
            assert!(overlay.system_prompt_append.is_none());
            assert!(matches!(
                checkpoint_sessions(&sessions),
                Err(error) if error.to_string().contains("SDK tool restrictions")
            ));
            sdk::remove_session("idle");
            let checkpoint = checkpoint_sessions(&sessions)?;
            assert!(agent.try_lock().is_err());
            {
                let write = sessions.write_for_test();
                tokio::pin!(write);
                assert!(futures::poll!(&mut write).is_pending());
            }
            drop(checkpoint);
            assert!(agent.try_lock().is_ok());
            Ok(())
        })
}

fn candidate() -> (tempfile::TempDir, PathBuf, FileIdentity) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jcode");
    std::fs::write(&path, b"\x7fELFfixture").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (path, metadata) = validate_path(&path).unwrap();
    (dir, path, metadata)
}

#[test]
fn idle_upgrade_reserves_explicit_candidate_and_blocks_racing_turn() {
    let (_dir, path, metadata) = candidate();
    let gate = ActivityGate::default();
    let UpgradeDecision::Ready(prepared) =
        reserve_upgrade(path.clone(), metadata, "1.2.4", "1.2.3", &gate).unwrap()
    else {
        panic!("expected idle upgrade")
    };
    assert_eq!(prepared.path, path);
    assert!(gate.try_enter().is_err());
    assert!(gate.try_idle().is_none());
    drop(prepared);
    assert!(gate.try_enter().is_ok());
}

#[test]
fn changed_candidate_after_progress_refuses_exec_and_releases_idle_gate() {
    let (_dir, path, metadata) = candidate();
    let gate = ActivityGate::default();
    let UpgradeDecision::Ready(prepared) =
        reserve_upgrade(path.clone(), metadata, "1.2.4", "1.2.3", &gate).unwrap()
    else {
        panic!("expected idle upgrade")
    };
    std::fs::write(&path, b"\x7fELFchanged-after-progress").unwrap();
    let mut command = jcode_env::command("/must-not-exec");
    let error = replace_after_delivery_checkpoint(&mut command, 0, &prepared).unwrap_err();
    assert!(error.to_string().contains("candidate changed"));
    drop(prepared);
    assert!(gate.try_enter().is_ok());
}

#[test]
fn failed_exec_releases_publication_fence_without_reentrant_logging() {
    let (_dir, path, metadata) = candidate();
    let gate = ActivityGate::default();
    let UpgradeDecision::Ready(prepared) =
        reserve_upgrade(path, metadata, "1.2.4", "1.2.3", &gate).unwrap()
    else {
        panic!("expected idle upgrade")
    };
    let bus = crate::bus::Bus::global();
    let checkpoint = bus.runtime_delivery_checkpoint().unwrap();
    let mut command = jcode_env::command("/jcode-test-missing-runtime/no-exec");
    let error = replace_after_delivery_checkpoint(&mut command, checkpoint, &prepared).unwrap();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    assert!(bus.try_runtime_delivery_idle(checkpoint).is_some());
    drop(prepared);
    assert!(gate.try_enter().is_ok());
}

#[test]
fn active_turn_or_tool_refuses_upgrade_without_firing_cancel() {
    let (_dir, path, metadata) = candidate();
    let gate = ActivityGate::default();
    let signal = jcode_agent_runtime::InterruptSignal::new();
    let turn = gate.try_enter().unwrap();
    let tool = gate.try_enter().unwrap();
    assert!(matches!(
        reserve_upgrade(path.clone(), metadata.clone(), "2.0.0", "1.0.0", &gate).unwrap(),
        UpgradeDecision::Busy
    ));
    assert!(!signal.is_set());
    drop(turn);
    assert!(matches!(
        reserve_upgrade(path, metadata, "2.0.0", "1.0.0", &gate).unwrap(),
        UpgradeDecision::Busy
    ));
    assert!(!signal.is_set());
    drop(tool);
    assert!(gate.try_idle().is_some());
}

#[test]
fn no_downgrade_or_same_version_reload_even_when_candidate_has_new_mtime() {
    let (_dir, path, metadata) = candidate();
    let gate = ActivityGate::default();
    for version in ["0.99.99", "1.2.3"] {
        assert!(matches!(
            reserve_upgrade(path.clone(), metadata.clone(), version, "1.2.3", &gate).unwrap(),
            UpgradeDecision::Unchanged
        ));
        assert!(gate.try_enter().is_ok());
    }
    for version in ["garbage", "1.2", "1.2.3.4", "1.2.3-dev"] {
        assert!(reserve_upgrade(path.clone(), metadata.clone(), version, "1.2.3", &gate).is_err());
    }
}

#[test]
fn rejects_invalid_candidate_paths_scripts_permissions_and_changes() {
    let (dir, path, metadata) = candidate();
    assert!(validate_path(Path::new("jcode")).is_err());
    assert!(validate_path(dir.path()).is_err());
    assert!(validate_path(&dir.path().join("missing")).is_err());
    std::fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
    assert!(validate_path(&path).is_err());
    assert!(
        reserve_upgrade(
            path.clone(),
            metadata,
            "2.0.0",
            "1.0.0",
            &ActivityGate::default()
        )
        .is_err()
    );
    std::fs::write(&path, b"\x7fELFfixture").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(validate_path(&path).is_err());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(validate_path(&path).is_err());
}

#[tokio::test]
async fn version_probe_rejects_non_jcode_executable() {
    assert!(probe_version(Path::new("/bin/true")).await.is_err());
}

#[tokio::test]
async fn invalid_native_upgrade_returns_status_without_exec_or_agent() {
    use tokio::io::AsyncBufReadExt;
    let (client, server) = crate::transport::stream_pair().unwrap();
    let (_, write) = server.into_split();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        std::collections::HashMap::new(),
    ));
    handle(7, "relative-jcode", &Arc::new(Mutex::new(write)), &sessions)
        .await
        .unwrap();
    let mut line = String::new();
    tokio::io::BufReader::new(client)
        .read_line(&mut line)
        .await
        .unwrap();
    let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["type"], "reload_progress");
    assert_eq!(reply["step"], "invalid");
    assert_eq!(reply["success"], false);
}

#[test]
fn upgrade_wire_request_is_lightweight_and_never_legacy_reload() {
    let request = crate::protocol::decode_request(
        r#"{"type":"upgrade_runtime","id":9,"candidate":"/bundle/jcode"}"#,
    )
    .unwrap();
    assert!(request.is_lightweight_control_request());
    assert_eq!(request.id(), 9);
    assert!(matches!(
        request,
        crate::protocol::Request::UpgradeRuntime { .. }
    ));
}
