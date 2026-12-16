use super::*;

#[test]
fn explicit_queue_resume_waits_for_persistence_even_if_the_turn_exits() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = jcode_env::EnvVarGuard::set("JCODE_HOME", home.path().as_os_str());
    let activity = ActivityRegistry::default();
    let session = "queue-stop-transaction";
    let turn = activity.admit_turn(session).unwrap();
    drop(activity.stop(session).unwrap());

    let (write, after_stop) = activity.admit_queue_write(session, true).unwrap();
    assert!(after_stop);
    drop(turn);
    assert!(activity.admit_turn(session).is_err());
    assert!(activity.admit_queue_delivery(session).is_err());
    drop(write);
    assert!(session_is_stopped(session));

    let (write, _) = activity.admit_queue_write(session, true).unwrap();
    assert!(write.commit_queue_resume(session));
    assert!(activity.admit_turn(session).is_err());
    drop(write);
    assert!(activity.admit_turn(session).is_ok());
}

#[test]
fn a_newer_stop_revokes_a_pending_queue_resume() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = jcode_env::EnvVarGuard::set("JCODE_HOME", home.path().as_os_str());
    let activity = ActivityRegistry::default();
    let session = "queue-stop-revocation";
    drop(activity.stop(session).unwrap());
    let (write, after_stop) = activity.admit_queue_write(session, true).unwrap();
    assert!(after_stop);
    drop(activity.stop(session).unwrap());

    assert!(!write.commit_queue_resume(session));
    drop(write);
    assert!(activity.admit_turn(session).is_err());
}

impl ActivityRegistry {
    /// Pause new turns until the returned hold drops. Running turns, queued
    /// prompts and stops are unaffected. Fails if a hold is already active.
    pub fn hold_new_turns(&self) -> Result<NewTurnHold> {
        self.hold(None, None)
    }

    pub(crate) fn hold_new_turns_for(&self, sessions: &[&str]) -> Result<NewTurnHold> {
        self.hold(
            Some(sessions.iter().map(|id| (*id).to_owned()).collect()),
            None,
        )
    }

    pub(crate) fn scoped_rollout_hold(&self, session_id: &str, id: &str) -> Result<NewTurnHold> {
        let reason = RolloutAdmissionHold {
            rollout_id: id.into(),
            phase: RolloutHoldPhase::Checkpointing,
            blockers: vec![RolloutBlocker {
                session_id: "session_calf".into(),
                turn_age_secs: Some(2280),
            }],
            deadline_unix_ms: 2_000_000_000_000,
            cancellable: true,
        };
        self.hold(Some(BTreeSet::from([session_id.to_owned()])), Some(reason))
    }

    fn hold(
        &self,
        sessions: Option<BTreeSet<String>>,
        rollout: Option<RolloutAdmissionHold>,
    ) -> Result<NewTurnHold> {
        let token = self.lock().start_hold(sessions, rollout)?;
        Ok(NewTurnHold {
            registry: self.clone(),
            token,
        })
    }

    pub(crate) async fn wait_for_checkpointable(
        &self,
        timeout: Duration,
        exempt: RolloutExemption<'_>,
    ) -> Result<AdmissionFence> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.fence(FencePolicy::Checkpointable, exempt) {
                Ok(fence) => return Ok(fence),
                Err(error) if tokio::time::Instant::now() >= deadline => return Err(error),
                Err(_) => {}
            }
            let _ = tokio::time::timeout_at(deadline, notified).await;
        }
    }

    pub fn in_tool(&self, session_id: &str, tool: &str) -> AdmissionGuard {
        self.in_tool_call(session_id, tool, "fixture")
    }
}

#[test]
fn boundary_drain_requires_the_running_tool_to_return_and_releases_on_deferral() {
    let _env = crate::storage::lock_test_env();
    let registry = ActivityRegistry::default();
    let _turn = registry.admit_turn("boundary-owner").unwrap();
    let tool = registry.in_tool_call("boundary-owner", "bash", "started");
    let drain = registry.begin_boundary_drain(None).unwrap();
    let token = registry.boundary_request("boundary-owner").unwrap();
    assert!(registry.admit_turn("incoming").is_err());
    let _parked = registry
        .park_boundary("boundary-owner", token, vec!["unstarted".into()])
        .unwrap();
    assert!(drain.parked_turns().is_empty());
    assert_eq!(registry.snapshot().drain_sessions(), ["boundary-owner"]);
    drop(tool);
    assert_eq!(drain.parked_turns()["boundary-owner"], ["unstarted"]);
    let window = registry
        .try_rollout_window(
            "rollout",
            None,
            false,
            true,
            tokio::time::Instant::now() + Duration::from_secs(1),
        )
        .unwrap()
        .unwrap();
    assert!(registry.admissions_closed());
    drop(window);
    assert!(registry.admit_turn("incoming").is_err());
    drop(drain);
    assert!(registry.boundary_request("boundary-owner").is_none());
    assert!(registry.admit_turn("incoming").is_ok());
    assert_eq!(registry.snapshot().drain_sessions(), ["boundary-owner"]);
}

#[test]
fn token_wrap_preserves_live_owners_and_fences() {
    let mut state = State {
        next_token: u64::MAX,
        revision: u64::MAX,
        fence: Some(0),
        ..Default::default()
    };
    state
        .sessions
        .entry("live".into())
        .or_default()
        .participants
        .insert(1, Participant::Execution);
    assert_eq!(state.next(), 2);
    assert_eq!(state.revision, 0);
    assert_eq!(state.fence, Some(0));
    assert!(state.sessions["live"].participants.contains_key(&1));
}

struct NeverProvider;
#[async_trait::async_trait]
impl crate::provider::Provider for NeverProvider {
    async fn complete(
        &self,
        _: &[crate::message::Message],
        _: &[crate::message::ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<crate::provider::EventStream> {
        anyhow::bail!("admission must not execute a provider")
    }
    fn name(&self) -> &str {
        "turn-activity-test"
    }
    fn fork(&self) -> Arc<dyn crate::provider::Provider> {
        Arc::new(Self)
    }
}

#[test]
fn production_admission_is_visible_before_execution_and_until_publication_drains() {
    let _env = crate::storage::lock_test_env();
    let agent = crate::agent::Agent::new(Arc::new(NeverProvider), crate::tool::Registry::empty());
    let id = agent.session_id().to_owned();
    let turn = agent.claim_server_turn().unwrap();
    let publication = turn.publication_pin();
    assert!(
        global()
            .snapshot()
            .session(&id)
            .is_some_and(|session| session.is_busy()),
        "accepted lease without execution must be busy"
    );
    drop(turn);
    assert!(
        global().snapshot().session(&id).unwrap().is_busy(),
        "queued publication retains ownership"
    );
    drop(publication);
    assert!(!global().snapshot().session(&id).unwrap().is_busy());
}

#[test]
fn production_tool_wait_is_busy_even_without_stream_or_roster() {
    let id = "activity_production_tool_lag";
    let tool = crate::running_tool_registry::register(id, "call", "bash");
    let snapshot = global().snapshot();
    let session = snapshot
        .session(id)
        .expect("tool lifecycle must be published");
    assert!(session.is_busy());
    assert_eq!(session.phase, TurnPhase::InTool);
    assert!(session.reason.contains("bash"));
    drop(tool);
    assert!(!global().snapshot().session(id).unwrap().is_busy());
}

#[test]
fn admitted_lease_is_busy_before_any_execution_or_streaming() {
    let activity = ActivityRegistry::default();
    let admitted = activity.admit("lease").unwrap();
    assert_eq!(activity.snapshot().busy_sessions(), ["lease"]);
    assert_eq!(
        activity.snapshot().session("lease").unwrap().phase,
        TurnPhase::Admitted
    );
    assert!(activity.try_quiescent().is_err());
    drop(admitted);
    assert_eq!(
        activity.snapshot().session("lease").unwrap().phase,
        TurnPhase::Terminal
    );
    assert!(activity.try_quiescent().is_ok());
}

#[tokio::test]
async fn reviewed_restart_waits_for_turns_and_then_fences_new_admission() {
    let activity = ActivityRegistry::default();
    let turn = activity.admit("reviewed-active-turn").unwrap();
    assert!(
        activity
            .wait_for_checkpointable(Duration::ZERO, RolloutExemption::default())
            .await
            .is_err()
    );
    drop(turn);
    let fence = activity
        .wait_for_checkpointable(Duration::ZERO, RolloutExemption::default())
        .await
        .unwrap();
    assert!(activity.admit("reviewed-new-turn").is_err());
    drop(fence);
    assert!(activity.admit("reviewed-new-turn").is_ok());
}

#[tokio::test]
async fn answer_cannot_leave_a_parked_turn_during_reviewed_replacement() {
    let activity = ActivityRegistry::default();
    let _turn = activity.admit("asking").unwrap();
    let (answer, received) = tokio::sync::oneshot::channel();
    let question = activity.wait_for_ask("asking", "question", received);
    tokio::pin!(question);
    assert!(futures::poll!(&mut question).is_pending());
    let fence = activity
        .wait_for_checkpointable(Duration::ZERO, RolloutExemption::default())
        .await
        .unwrap();
    answer.send("B").unwrap();
    assert!(futures::poll!(&mut question).is_pending());
    drop(fence);
    assert_eq!(question.await.unwrap(), "B");
}

#[tokio::test]
async fn capture_includes_initiator_but_wait_policy_excludes_it() {
    let activity = ActivityRegistry::default();
    let _initiator = activity.admit("initiator").unwrap();
    let _peer = activity.admit("peer").unwrap();
    let fence = activity.close_admission().unwrap();
    let capture = fence.snapshot().recovery_sessions(Some("initiator"));
    assert_eq!(capture, ["initiator", "peer"]);
    for id in &capture {
        activity.checkpoint_requested(id);
    }
    let watched = capture
        .into_iter()
        .filter(|id| id != "initiator")
        .collect::<Vec<_>>();
    activity.checkpointed("peer");
    assert!(
        activity
            .wait_for_checkpoints(&watched, Duration::ZERO)
            .await
            .is_empty()
    );
    assert!(
        activity
            .snapshot()
            .session("initiator")
            .unwrap()
            .checkpoint_pending
    );
}

#[tokio::test]
async fn checkpoint_timeout_names_unsaved_and_senderless_sessions() {
    let activity = ActivityRegistry::default();
    let unsaved = activity.admit("unsaved").unwrap();
    let _senderless = activity.admit("senderless").unwrap();
    let _fence = activity.close_admission().unwrap();
    for id in ["unsaved", "senderless"] {
        activity.checkpoint_requested(id);
    }
    drop(unsaved);
    let unfinished = activity
        .wait_for_checkpoints(
            &["unsaved".into(), "senderless".into()],
            Duration::from_millis(1),
        )
        .await;
    assert_eq!(
        unfinished
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        ["senderless", "unsaved"]
    );
    assert!(
        unfinished[1]
            .reason
            .contains("without checkpoint acknowledgement")
    );
}

#[test]
fn admission_between_snapshot_and_exec_fence_cannot_be_lost() {
    let activity = ActivityRegistry::default();
    assert!(activity.snapshot().busy_sessions().is_empty());
    let accepted = activity.admit("raced").unwrap();
    assert!(activity.try_quiescent().is_err());
    let reload = activity.close_admission().unwrap();
    assert_eq!(reload.snapshot().recovery_sessions(None), ["raced"]);
    assert!(activity.admit("retryable").is_err());
    drop(accepted);
    assert!(reload.ensure_quiescent().is_ok());
    drop(reload);
    let retry = activity.admit("retryable").unwrap();
    assert!(activity.snapshot().session("retryable").unwrap().is_busy());
    drop(retry);
}

#[tokio::test]
async fn ask_blocked_is_checkpointable_without_waiting_for_user_answer() {
    let activity = ActivityRegistry::default();
    let admitted = activity.admit("asking").unwrap();
    let ask = activity.park_ask("asking", "question");
    assert_eq!(
        activity.snapshot().session("asking").unwrap().phase,
        TurnPhase::AskBlocked
    );
    assert!(
        activity
            .snapshot()
            .session("asking")
            .unwrap()
            .is_checkpointable()
    );
    activity.checkpoint_requested("asking");
    drop(ask);
    activity.checkpointed("asking");
    assert!(
        activity
            .wait_for_checkpoints(&["asking".into()], Duration::ZERO)
            .await
            .is_empty()
    );
    assert!(
        activity.snapshot().session("asking").unwrap().is_busy(),
        "publication lease is still active"
    );
    drop(admitted);
    assert!(activity.snapshot().busy_sessions().is_empty());
}

#[test]
fn renamed_participants_release_by_identity_not_stale_session_name() {
    let activity = ActivityRegistry::default();
    let guard = activity.admit("old").unwrap();
    activity.rename_session("old", "new");
    assert_eq!(activity.snapshot().busy_sessions(), ["new"]);
    drop(guard);
    assert!(activity.snapshot().busy_sessions().is_empty());
}

#[test]
fn drain_excludes_checkpointable_asks_but_idle_upgrade_still_sees_ownership() {
    let activity = ActivityRegistry::default();
    let _ask_turn = activity.admit("asking").unwrap();
    let _ask = activity.park_ask("asking", "question");
    let _tool_turn = activity.admit("tool").unwrap();
    let _tool = activity.in_tool("tool", "bash");
    let _admitted = activity.admit("accepted").unwrap();
    let _checkpointed = activity.admit("saved").unwrap();
    activity.checkpoint_requested("saved");
    activity.checkpointed("saved");
    let snapshot = activity.snapshot();
    assert_eq!(snapshot.drain_sessions(), ["accepted", "tool"]);
    assert_eq!(
        snapshot.busy_sessions(),
        ["accepted", "asking", "saved", "tool"]
    );
    assert!(activity.try_quiescent().is_err());
}

/// A provider whose first request asks the turn for a checkpoint and then
/// fills the disk: the sessions directory can no longer be written.
struct FullDiskProvider(std::sync::Mutex<Option<String>>);

#[async_trait::async_trait]
impl crate::provider::Provider for FullDiskProvider {
    async fn complete(
        &self,
        _: &[crate::message::Message],
        _: &[crate::message::ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<crate::provider::EventStream> {
        let session_id = self.0.lock().unwrap().clone().unwrap();
        global().checkpoint_requested(&session_id);
        let sessions = crate::storage::jcode_dir().unwrap().join("sessions");
        std::fs::remove_dir_all(&sessions).unwrap();
        std::fs::write(&sessions, b"disk full").unwrap();
        Ok(Box::pin(futures::stream::iter([
            Ok(crate::message::StreamEvent::TextDelta("done".into())),
            Ok(crate::message::StreamEvent::MessageEnd { stop_reason: None }),
        ])))
    }
    fn name(&self) -> &str {
        "full-disk-test"
    }
    fn fork(&self) -> Arc<dyn crate::provider::Provider> {
        Arc::new(Self(std::sync::Mutex::new(self.0.lock().unwrap().clone())))
    }
}

#[tokio::test]
async fn failed_checkpoint_save_reaches_the_waiting_reload_before_its_timeout() {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let provider = Arc::new(FullDiskProvider(std::sync::Mutex::new(None)));
    let mut agent = crate::agent::Agent::new(provider.clone(), crate::tool::Registry::empty());
    let id = agent.session_id().to_owned();
    *provider.0.lock().unwrap() = Some(id.clone());
    let (events, _received) = tokio::sync::mpsc::unbounded_channel();
    // The turn's own outcome is not what the reload waits for.
    let _ = agent
        .run_once_streaming_mpsc("save me", Vec::new(), None, events)
        .await;

    let started = std::time::Instant::now();
    let unfinished = global()
        .wait_for_checkpoints(std::slice::from_ref(&id), Duration::from_secs(5))
        .await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a failed save must not be waited out"
    );
    assert_eq!(unfinished.len(), 1);
    assert!(
        unfinished[0].reason.contains("checkpoint save failed"),
        "{}",
        unfinished[0].reason
    );
}

#[tokio::test]
async fn reviewed_fence_does_not_wait_for_its_initiator_or_sessions_parked_on_it() {
    let activity = ActivityRegistry::default();
    let _initiator = activity.admit("initiator").unwrap();
    let _waiter = activity.admit("waiter").unwrap();
    let _wait_tool = activity.awaiting_tool("waiter", ROLLOUT_WAIT_TOOL, "call");
    let _running = activity.in_tool_call("waiter", ROLLOUT_WAIT_TOOL, "call");
    let _parked = activity.rollout_wait("waiter", "call", "rollout_1");
    let exempt = RolloutExemption {
        rollout: Some("rollout_1"),
        initiator: Some("initiator"),
    };
    assert!(
        activity
            .wait_for_checkpointable(Duration::ZERO, RolloutExemption::default())
            .await
            .is_err()
    );
    assert!(
        activity
            .wait_for_checkpointable(
                Duration::ZERO,
                RolloutExemption {
                    rollout: Some("rollout_other"),
                    ..exempt
                }
            )
            .await
            .is_err(),
        "a waiter on another rollout still blocks"
    );
    assert!(
        activity
            .wait_for_checkpointable(Duration::ZERO, exempt)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn hold_pauses_new_turns_until_released_and_remembers_who_waited() {
    let activity = ActivityRegistry::default();
    let _running = activity.admit("running").unwrap();
    let hold = activity.hold_new_turns().unwrap();
    assert!(activity.hold_new_turns().is_err(), "one hold at a time");

    assert!(activity.admit_turn("fresh").is_err());
    assert!(
        activity.admit("fresh").is_ok(),
        "worker control and queue writes are not new turns"
    );
    assert!(activity.admit_queue_delivery("fresh").is_ok());
    // Running work and stops keep going: the hold only refuses new turns.
    let _tool = activity.in_tool_call("running", "bash", "call");

    assert_eq!(activity.defer_if_held("fresh", 1), Some(true));
    assert_eq!(activity.defer_if_held("fresh", 1), Some(false));
    assert_eq!(activity.defer_if_held("fresh", 2), Some(true));

    let waiter = activity.wait_new_turns_open("fresh");
    tokio::pin!(waiter);
    assert!(futures::poll!(&mut waiter).is_pending());
    drop(hold);
    waiter.await;
    assert!(activity.admit_turn("another").is_ok());
    assert_eq!(activity.defer_if_held("fresh", 1), None);
}

#[tokio::test]
async fn replacement_fence_releases_the_hold_early() {
    let activity = ActivityRegistry::default();
    let hold = activity.hold_new_turns().unwrap();
    let fence = activity.close_admission().unwrap();
    activity.release_new_turn_hold();
    assert!(
        activity.admit_turn("late").is_err(),
        "the fence still refuses"
    );
    drop(fence);
    assert!(activity.admit_turn("late").is_ok());
    drop(hold);
    assert!(
        activity.hold_new_turns().is_ok(),
        "a stale guard cannot clear a new hold"
    );
}

#[tokio::test(start_paused = true)]
async fn rollout_wait_admits_other_turns_then_bounds_its_hold() {
    use crate::reload_state::rollout::RolloutReload;
    use tokio::time::{Instant, advance};

    let activity = ActivityRegistry::default();
    let running = activity.admit_turn("running").unwrap();
    let rollout = RolloutReload {
        id: "rollout_fixture".into(),
        deadline: Instant::now() + Duration::from_secs(900),
        force: false,
        cancellation: None,
    };
    let gate = activity.wait_for_rollout_window(&rollout.id, None, false, false, rollout.deadline);
    tokio::pin!(gate);
    assert!(futures::poll!(&mut gate).is_pending());
    advance(Duration::from_secs(120)).await;
    let second = activity
        .admit_turn("second")
        .expect("waiting must admit even after two minutes");
    drop(running);
    assert!(
        futures::poll!(&mut gate).is_pending(),
        "a turn admitted while waiting still owns its lease"
    );
    drop(second);
    let window = gate.await.unwrap();
    assert!(activity.admit_turn("held").is_err());
    let hold = activity
        .rollout_hold()
        .expect("held sends have a typed reason");
    assert_eq!(hold.rollout_id, rollout.id);
    assert_eq!(window.deadline - Instant::now(), Duration::from_secs(30));

    let blocked = async {
        let result = rollout
            .until(window.deadline, std::future::pending::<Result<()>>())
            .await;
        drop(window);
        result
    };
    tokio::pin!(blocked);
    assert!(futures::poll!(&mut blocked).is_pending());
    advance(Duration::from_secs(30)).await;
    assert!(blocked.await.is_err());
    assert!(
        activity.admit_turn("held").is_ok(),
        "the expired rollout must release held input"
    );
    assert!(activity.rollout_hold().is_none());
}
