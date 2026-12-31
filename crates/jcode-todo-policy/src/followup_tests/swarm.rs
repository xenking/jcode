use super::*;

fn assigned(content: &str, owner: &str) -> TodoItem {
    TodoItem {
        assigned_to: Some(owner.into()),
        ..todo(content, "in_progress")
    }
}

#[test]
fn todo_assigned_to_another_session_is_not_actionable() {
    let mut policy = FollowUpPolicy::new(true);
    let mut state = snapshot(vec![assigned("worker lane", "swarm-worker")]);
    state.session_id = "coordinator".into();
    for _ in 0..4 {
        assert_eq!(policy.decide(&state), Decision::default());
    }
    // Own work in the same list is still poked, and names only that work.
    state.todos.push(todo("mine", "pending"));
    let message = policy.decide(&state).follow_up.unwrap().message;
    assert!(message.contains("mine"));
    assert!(!message.contains("worker lane"));
    // `@self`, empty and the session's own id are this session's work.
    for owner in ["@self", "", "coordinator"] {
        let mut own = snapshot(vec![assigned("own lane", owner)]);
        own.session_id = "coordinator".into();
        assert_eq!(
            kind(&FollowUpPolicy::new(true).decide(&own)),
            Some(FollowUpKind::IncompleteTodos),
            "{owner:?}"
        );
    }
}

#[test]
fn assigned_elsewhere_todo_does_not_reach_final_response_gates() {
    let mut policy = FollowUpPolicy::new(true);
    let mut state = snapshot(vec![assigned("worker lane", "swarm-worker")]);
    state.session_id = "coordinator".into();
    state
        .todos
        .push(done("finished", ConfidenceState::Verified));
    assert_eq!(policy.decide(&state), Decision::default());
}

#[test]
fn running_swarm_members_suppress_poke_without_spending_budget() {
    let mut policy = FollowUpPolicy::new(true);
    let mut state = snapshot(vec![todo("own work", "pending")]);
    state.session_id = "coordinator".into();
    state.running_swarm_members = vec!["worker-1".into()];
    for _ in 0..10 {
        assert_eq!(policy.decide(&state), Decision::default());
    }
    state.running_swarm_members.clear();
    for _ in 0..INCOMPLETE_TODO_MAX_ATTEMPTS {
        assert_eq!(
            kind(&policy.decide(&state)),
            Some(FollowUpKind::IncompleteTodos)
        );
    }
    assert_skipped(policy.decide(&state), "open todos are unchanged");
}

#[test]
fn pending_swarm_await_suppresses_poke_without_spending_budget() {
    // Desktop decides from `get_todo_state`, which cannot list running swarm
    // members but does report a live wake-enabled await. An open todo that
    // carries no `waiting_on` must still not be poked while that await runs.
    let mut policy = FollowUpPolicy::new(true);
    let mut state = snapshot(vec![todo("roll out after workers", "pending")]);
    state.session_id = "coordinator".into();
    state.pending_swarm_await = Some(true);
    for _ in 0..10 {
        assert_eq!(policy.decide(&state), Decision::default());
    }
    for settled in [Some(false), None] {
        let mut policy = policy.clone();
        state.pending_swarm_await = settled;
        assert_eq!(
            kind(&policy.decide(&state)),
            Some(FollowUpKind::IncompleteTodos),
            "{settled:?}"
        );
    }
}

#[test]
fn swarm_member_status_classification() {
    for status in [
        "queued",
        "running",
        "running_stale",
        "streaming",
        "thinking",
    ] {
        assert!(swarm_member_is_working(status), "{status}");
    }
    for status in ["ready", "completed", "failed", "stopped", "crashed", "done"] {
        assert!(!swarm_member_is_working(status), "{status}");
    }
}
