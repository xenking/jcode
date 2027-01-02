use super::*;

#[test]
fn live_background_merge_keeps_running_await_dependencies() {
    let mut snapshot = open_snapshot();
    snapshot.todos[0].waiting_on = vec!["await-swarm-1".into()];
    snapshot.running_background_tasks = vec!["await-swarm-1".into()];
    merge_live_background_tasks(&mut snapshot, vec!["bg-other".into()]);
    assert!(
        snapshot
            .running_background_tasks
            .iter()
            .any(|id| id == "await-swarm-1")
    );
    let mut state = enabled_state();
    assert!(next_followup(&mut state, &snapshot).follow_up.is_none());
}

fn assigned_snapshot(owner: &str) -> todo::followup::TodoSnapshot {
    let mut snapshot = open_snapshot();
    snapshot.session_id = "coordinator".into();
    snapshot.todos[0].assigned_to = Some(owner.into());
    snapshot
}

#[test]
fn todo_assigned_to_a_worker_is_never_poked_by_the_server_loop() {
    let mut state = enabled_state();
    let snapshot = assigned_snapshot("swarm-worker");
    for _ in 0..10 {
        assert!(next_followup(&mut state, &snapshot).follow_up.is_none());
    }
    assert!(
        next_followup(&mut enabled_state(), &assigned_snapshot("coordinator"))
            .follow_up
            .is_some()
    );
}

#[test]
fn running_swarm_members_defer_the_server_loop_poke() {
    let mut state = enabled_state();
    let mut snapshot = open_snapshot();
    snapshot.running_swarm_members = vec!["worker".into()];
    for _ in 0..10 {
        assert!(next_followup(&mut state, &snapshot).follow_up.is_none());
    }
    snapshot.running_swarm_members.clear();
    assert!(next_followup(&mut state, &snapshot).follow_up.is_some());
}

#[test]
fn server_loop_stops_after_a_poke_turn_without_tool_calls() {
    let mut state = enabled_state();
    let snapshot = open_snapshot();
    assert!(next_followup(&mut state, &snapshot).follow_up.is_some());
    state.policy.record_turn(false);
    // The record must survive the persisted state round trip.
    state = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
    for _ in 0..5 {
        assert!(next_followup(&mut state, &snapshot).follow_up.is_none());
    }
}

fn stored(content: Vec<ContentBlock>) -> crate::session::StoredMessage {
    crate::test_history::stored("m", Role::Assistant, content)
}

#[test]
fn turn_tool_call_detection_only_looks_at_new_messages() {
    let text = || ContentBlock::Text {
        text: "nothing to do".into(),
        cache_control: None,
    };
    let tool = || ContentBlock::ToolUse {
        id: "t".into(),
        name: "bash".into(),
        input: json!({}),
        thought_signature: None,
    };
    let history = vec![stored(vec![tool()]), stored(vec![text()])];
    assert!(!turn_had_tool_calls(history.get(2..)), "no new messages");
    let mut with_text = history.clone();
    with_text.push(stored(vec![text()]));
    assert!(
        !turn_had_tool_calls(with_text.get(2..)),
        "old tool use ignored"
    );
    let mut with_tool = with_text.clone();
    with_tool.push(stored(vec![tool()]));
    assert!(turn_had_tool_calls(with_tool.get(2..)));
    assert!(
        turn_had_tool_calls(history.get(5..)),
        "compaction is progress"
    );
}

#[test]
fn user_cancel_suppresses_auto_poke_until_the_user_sends_something() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    initialize_remote_session("cancelled-session", true).unwrap();
    todo::save_todos("cancelled-session", &open_snapshot().todos).unwrap();
    let snapshot = || snapshot("cancelled-session").unwrap();
    let poked = |session: &str| {
        decide_followup(session, &snapshot(), false)
            .unwrap()
            .follow_up
            .is_some()
    };

    set_user_stopped("cancelled-session", true);
    assert!(!poked("cancelled-session"), "cancel stops re-poking");
    assert!(!poked("cancelled-session"), "pause lasts until new input");
    set_user_stopped("cancelled-session", false);
    assert!(
        poked("cancelled-session"),
        "user input resumes continuation"
    );

    // A cancel on a session that never armed poke keeps the host default.
    let id = "fresh-session";
    set_user_stopped(id, true);
    set_user_stopped(id, false);
    let path = state_path(id).unwrap();
    let state = read_state(&path).unwrap();
    assert_eq!(
        state.poke_enabled,
        crate::config::config().features.auto_poke
    );
    let original = serde_json::to_string_pretty(&state).unwrap() + "\n\n";
    std::fs::write(&path, &original).unwrap();
    set_user_stopped(id, false);
    assert_eq!(std::fs::read_to_string(path).unwrap(), original);
}

#[test]
fn poke_pause_rearms_on_next_user_turn_while_explicit_off_stays_off() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    let session_id = "session_escape_rearm_test";
    initialize_remote_session(session_id, true).unwrap();
    todo::save_todos(session_id, &open_snapshot().todos).unwrap();
    assert!(
        read_state(&state_path(session_id).unwrap())
            .unwrap()
            .poke_enabled
    );

    let (paused, _) = control(session_id, "poke", &["pause".into()])
        .unwrap()
        .unwrap();
    assert_eq!(paused["poke_enabled"], false);
    let state = read_state(&state_path(session_id).unwrap()).unwrap();
    let paused_at = state.paused_at_unix_secs.unwrap();
    let initial_fp = state.paused_todo_fingerprint.clone();
    assert!(!state.poke_enabled);
    assert!(state.rearm_on_user_turn);
    assert!(!state.user_prompt_since_pause);

    // Timeout alone without a user prompt does NOT re-arm.
    let mut no_prompt_state = state.clone();
    assert!(
        maybe_rearm_paused_state(
            session_id,
            &mut no_prompt_state,
            paused_at + INTERRUPT_PAUSE_REARM_SECS,
            initial_fp.as_deref()
        )
        .is_none()
    );
    assert!(!no_prompt_state.poke_enabled);

    // A user prompt alone before the 5-minute timeout does NOT re-arm yet,
    // but marks user_prompt_since_pause = true.
    assert!(!persist_user_stopped(session_id, false).unwrap());
    let mut state = read_state(&state_path(session_id).unwrap()).unwrap();
    assert!(!state.poke_enabled);
    assert!(state.user_prompt_since_pause);

    // Once 5 minutes have elapsed AND a user prompt has been sent, it re-arms.
    assert!(
        maybe_rearm_paused_state(
            session_id,
            &mut state,
            paused_at + 10,
            initial_fp.as_deref()
        )
        .is_none()
    );
    assert_eq!(
        maybe_rearm_paused_state(
            session_id,
            &mut state,
            paused_at + INTERRUPT_PAUSE_REARM_SECS,
            initial_fp.as_deref()
        ),
        Some("pause_timeout_and_user_turn")
    );
    assert!(state.poke_enabled);
    assert!(!state.rearm_on_user_turn);
    assert!(!state.user_prompt_since_pause);

    control(session_id, "poke", &["on".into()])
        .unwrap()
        .unwrap();
    let (stopped, _) = control(session_id, "poke", &["off".into()])
        .unwrap()
        .unwrap();
    assert_eq!(stopped["poke_enabled"], false);
    assert!(!persist_user_stopped(session_id, false).unwrap());
    let state = read_state(&state_path(session_id).unwrap()).unwrap();
    assert!(!state.poke_enabled);
    assert!(!state.rearm_on_user_turn);

    control(session_id, "poke", &["pause".into()])
        .unwrap()
        .unwrap();
    assert!(!persist_user_stopped(session_id, false).unwrap());
    assert!(
        !read_state(&state_path(session_id).unwrap())
            .unwrap()
            .poke_enabled
    );

    control(session_id, "poke", &["on".into()])
        .unwrap()
        .unwrap();
    control(session_id, "poke", &["pause".into()])
        .unwrap()
        .unwrap();
    let mut state = read_state(&state_path(session_id).unwrap()).unwrap();
    assert_eq!(
        maybe_rearm_paused_state(
            session_id,
            &mut state,
            paused_at + 1,
            Some("[{\"changed\":true}]")
        ),
        Some("todos_updated_after_interrupt")
    );
    assert!(state.poke_enabled);
}
