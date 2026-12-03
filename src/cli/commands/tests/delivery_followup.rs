use super::*;

#[test]
fn run_delivery_continues_empty_and_completed_snapshots_without_quality_review() {
    let mut completed = test_todo("ship", "completed", "high", None, None);
    completed.group = Some("ship".into());
    for todos in [vec![], vec![completed]] {
        let mut budget = todo_followup::RunDeliveryBudget::default();
        let goals = || Ok(vec![run_delivery_goal("ship")]);
        let message = crate::todo::undelivered_goal_message(&todos, &goals().unwrap()).unwrap();
        assert_eq!(
            budget.follow_up(&todos, goals, true).unwrap(),
            Some(Err("turn_limit"))
        );
        assert_eq!(
            budget.follow_up(&todos, goals, false).unwrap(),
            Some(Ok(message))
        );
        assert_eq!(
            budget.follow_up(&todos, goals, false).unwrap(),
            Some(Err("unchanged_delivery"))
        );
        let mut goal = run_delivery_goal("ship");
        goal.delivery_state = Some(crate::todo::DeliveryState::Delivered);
        assert_eq!(
            budget.follow_up(&todos, || Ok(vec![goal]), false).unwrap(),
            None
        );
    }
}

#[test]
fn run_delivery_defers_to_open_work_and_bounds_changing_messages() {
    let mut budget = todo_followup::RunDeliveryBudget::default();
    let open = dependency_todo("waiting", &["task"]);
    assert_eq!(
        budget
            .follow_up(&[open], || panic!("open work takes precedence"), false)
            .unwrap(),
        None
    );
    for i in 0..crate::todo::INCOMPLETE_TODO_MAX_ATTEMPTS {
        assert!(matches!(
            budget
                .follow_up(&[], || Ok(vec![run_delivery_goal(&i.to_string())]), false)
                .unwrap(),
            Some(Ok(_))
        ));
    }
    assert_eq!(
        budget
            .follow_up(&[], || Ok(vec![run_delivery_goal("new")]), false)
            .unwrap(),
        Some(Err("delivery_attempt_limit"))
    );
}

#[test]
fn run_delivery_reports_goal_loading_errors() {
    let mut budget = todo_followup::RunDeliveryBudget::default();
    let failure = budget
        .follow_up(&[], || Err(anyhow::anyhow!("unreadable goals")), false)
        .unwrap_err();
    assert_eq!(failure.to_string(), "unreadable goals");
}

#[test]
fn run_auto_poke_default_skips_quality_reviews_but_keeps_unfinished_work() {
    let mut spiked = test_todo(
        "a",
        "completed",
        "high",
        Some(ConfidenceState::Speculative),
        Some(ConfidenceState::Verified),
    );
    spiked.confidence_history = vec![ConfidenceState::Speculative, ConfidenceState::Verified];
    for todo in [spiked, test_todo("b", "completed", "high", None, None)] {
        assert!(
            build_run_auto_poke_follow_up_from_todos(
                false,
                &[todo],
                false,
                Some("stale digest".into())
            )
            .is_none()
        );
    }
    let open = test_todo("open", "pending", "high", None, None);
    assert!(matches!(
        build_run_auto_poke_follow_up_from_todos(false, &[open], false, None),
        Some(RunAutoPokeFollowUp::Incomplete { .. })
    ));
}
