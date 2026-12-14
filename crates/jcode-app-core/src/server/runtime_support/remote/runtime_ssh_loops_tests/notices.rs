use super::*;

#[test]
fn waiting_on_running_tasks_never_notifies_and_suppression_notices_do_not_repeat() {
    let mut snapshot = open_snapshot();
    let mut state = enabled_state();
    snapshot.todos[0].waiting_on = vec!["await-task".into()];
    snapshot.running_background_tasks = vec!["await-task".into()];
    for _ in 0..3 {
        assert_eq!(
            next_followup(&mut state, &snapshot),
            todo::followup::Decision::default()
        );
    }
    // A suppression reason is announced once, not after every turn.
    let mut paused = LoopState::default();
    let open = open_snapshot();
    let first = next_followup(&mut paused, &open);
    assert!(first.notice.unwrap().contains("auto-poke is off"));
    for _ in 0..3 {
        assert!(next_followup(&mut paused, &open).notice.is_none());
    }
    // A different reason is new information.
    paused.workflow = Some(Workflow {
        kind: "improve".into(),
        active: false,
        plan_only: false,
        focus: None,
    });
    assert!(
        next_followup(&mut paused, &open)
            .notice
            .unwrap()
            .contains("stopped")
    );
}

#[tokio::test]
async fn auto_poke_off_notice_rearms_after_todos_complete_or_clear() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    crate::config::Config::invalidate_cache();
    let mut agent = Agent::new_with_initial_working_dir(
        Arc::new(RecordingProvider::default()),
        crate::tool::Registry::empty(),
        home.path().to_str(),
    );
    let session_id = agent.session_id().to_owned();
    initialize_remote_session(&session_id, false).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut open = open_snapshot().todos;
    let mut completed = open.clone();
    completed[0].status = "completed".into();

    for (id, closed) in [
        ("first-task", Some(completed.as_slice())),
        ("second-task", Some(&[][..])),
        ("third-task", None),
    ] {
        open[0].id = id.into();
        todo::save_todos(&session_id, &open).unwrap();
        run_followups(&mut agent, tx.clone()).await.unwrap();
        assert!(
            matches!(rx.try_recv(), Ok(ServerEvent::Notification { message, .. }) if message == "Auto-poke skipped: auto-poke is off. Use /poke on to enable it."),
            "new work ({id}) should get the auto-poke-off notice"
        );
        run_followups(&mut agent, tx.clone()).await.unwrap();
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        if let Some(closed) = closed {
            todo::save_todos(&session_id, closed).unwrap();
            run_followups(&mut agent, tx.clone()).await.unwrap();
            assert!(matches!(
                rx.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
        }
    }
}

#[test]
fn resumed_todo_completion_rearms_auto_poke_notices_without_emitting_one() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    let cases = [
        (
            false,
            "Auto-poke skipped: auto-poke is off. Use /poke on to enable it.",
        ),
        (
            true,
            "Auto-poke skipped: finish remote work: needs your authorization: Grant access",
        ),
    ];
    let reopened = cases.map(|(enabled, notice)| {
        let session_id = format!("resume-completion-{enabled}");
        initialize_remote_session(&session_id, enabled).unwrap();
        let mut snapshot = open_snapshot();
        snapshot.todos[0].requires_user_auth = Some(todo::TodoUserAuth {
            reason: "Grant access".into(),
        });
        let decide =
            |snapshot: &_, resumed| decide_followup(&session_id, snapshot, resumed).unwrap();
        assert_eq!(decide(&snapshot, false).notice.as_deref(), Some(notice));
        assert_eq!(decide(&snapshot, true), Default::default());
        assert_eq!(decide(&snapshot, false), Default::default());

        snapshot.todos[0].status = "completed".into();
        assert_eq!(decide(&snapshot, true), Default::default());
        snapshot.todos[0].status = "pending".into();
        snapshot.todos[0].id = "new-task".into();
        decide(&snapshot, false).notice
    });
    assert_eq!(reopened, cases.map(|(_, notice)| Some(notice.to_owned())));
}
