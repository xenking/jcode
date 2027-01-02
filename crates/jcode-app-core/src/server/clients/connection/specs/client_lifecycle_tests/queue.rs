use super::*;

#[test]
fn fifo_queue_keeps_the_second_prompt_and_persists_its_mode() {
    use jcode_agent_runtime::QueuedMessageMode::Queue;
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control =
        SessionControlHandle::cancel_only("fifo_queue_test", queue, InterruptSignal::new());
    for (id, image) in [("first", "aW1hZ2Ux"), ("second", "aW1hZ2Uy")] {
        control
            .enqueue_user_prompt(
                id.into(),
                id.into(),
                vec![("image/png".into(), image.into())],
                Queue,
                None,
            )
            .unwrap();
    }
    let batch = control.take_user_prompt_batch(false).unwrap();
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].client_id.as_deref(), Some("first"));
    assert_eq!(batch[0].images[0].1, "aW1hZ2Ux");
    let remaining = control.queued_user_prompts().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].client_id, "second");
    let restored = crate::soft_interrupt_store::load("fifo_queue_test").unwrap();
    assert_eq!(restored[1].mode, Queue);
    assert_eq!(restored[1].images[0].1, "aW1hZ2Uy");
}

#[test]
fn queue_remove_and_reorder_are_atomic_against_claim() {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control =
        SessionControlHandle::cancel_only("queue_atomic_test", queue, InterruptSignal::new());
    for id in ["a", "b", "c"] {
        control
            .enqueue_user_prompt(
                id.into(),
                id.into(),
                vec![],
                jcode_agent_runtime::QueuedMessageMode::AfterYield,
                None,
            )
            .unwrap();
    }
    assert!(
        control
            .reorder_user_prompts(&["a".into(), "a".into(), "c".into()])
            .is_err()
    );
    control
        .reorder_user_prompts(&["c".into(), "a".into(), "b".into()])
        .unwrap();
    assert_eq!(
        control
            .take_next_user_prompt(false)
            .unwrap()
            .unwrap()
            .client_id
            .as_deref(),
        Some("c")
    );
    assert_eq!(
        control.remove_user_prompt("c", "conn-1").unwrap(),
        crate::protocol::QueuedPromptRemovalOutcome::InFlight
    );
    assert_eq!(
        control.remove_user_prompt("a", "conn-1").unwrap(),
        crate::protocol::QueuedPromptRemovalOutcome::Removed
    );
    assert_eq!(
        control.remove_user_prompt("missing", "conn-1").unwrap(),
        crate::protocol::QueuedPromptRemovalOutcome::NotFound
    );
    assert_eq!(
        control
            .queued_user_prompts()
            .unwrap()
            .iter()
            .map(|p| p.client_id.as_str())
            .collect::<Vec<_>>(),
        vec!["b"]
    );
}

#[test]
fn queued_edit_hold_survives_turn_end_and_saves_in_place_once() {
    use crate::protocol::QueuedPromptEditOutcome;
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control =
        SessionControlHandle::cancel_only("queue_edit_test", queue.clone(), InterruptSignal::new());
    for (id, mode) in [
        ("a", jcode_agent_runtime::QueuedMessageMode::Steer),
        ("b", jcode_agent_runtime::QueuedMessageMode::AfterYield),
        ("c", jcode_agent_runtime::QueuedMessageMode::Steer),
    ] {
        control
            .enqueue_user_prompt(id.into(), format!("text {id}"), vec![], mode, None)
            .unwrap();
    }
    control
        .set_user_prompt_editing("b", "conn-1", true)
        .unwrap();
    let prompts = control.queued_user_prompts().unwrap();
    assert_eq!(
        prompts
            .iter()
            .map(|prompt| prompt.client_id.as_str())
            .collect::<Vec<_>>(),
        ["a", "b", "c"]
    );
    assert!(prompts[1].editing, "the held item is marked editing");

    let batch = control.take_user_prompt_batch(false).unwrap();
    assert_eq!(
        batch
            .iter()
            .filter_map(|prompt| prompt.client_id.as_deref())
            .collect::<Vec<_>>(),
        ["a", "c"],
        "a held prompt must never be drained"
    );
    let remaining = control.queued_user_prompts().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].client_id, "b");

    // A second connection cannot take over the editor, release, mutate,
    // or remove the message held by the first.
    for editing in [true, false] {
        assert!(
            control
                .set_user_prompt_editing("b", "conn-2", editing)
                .is_err()
        );
    }
    assert!(
        control
            .edit_user_prompt("b", "conn-2", "wrong".into(), vec![], vec![])
            .is_err()
    );
    assert!(control.remove_user_prompt("b", "conn-2").is_err());
    assert_eq!(control.queued_user_prompts().unwrap()[0].content, "text b");
    assert!(!crate::incoming_message::release_edits(
        "queue_edit_test",
        &queue,
        "conn-2"
    ));
    assert!(control.queued_user_prompts().unwrap()[0].editing);

    assert_eq!(
        control
            .edit_user_prompt("b", "conn-1", "text b edited".into(), vec![], vec![])
            .unwrap(),
        QueuedPromptEditOutcome::Edited
    );
    let prompts = control.queued_user_prompts().unwrap();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].content, "text b edited");
    assert_eq!(
        prompts[0].mode,
        crate::protocol::QueuedPromptMode::AfterYield,
        "saving an edit keeps the delivery mode"
    );
    assert!(!prompts[0].editing, "a saved edit releases the hold");

    let next = control.take_next_user_prompt(false).unwrap().unwrap();
    assert_eq!(next.content, "text b edited");
    assert!(control.take_next_user_prompt(false).unwrap().is_none());
    assert_eq!(
        control
            .edit_user_prompt("b", "conn-1", "late".into(), vec![], vec![])
            .unwrap(),
        QueuedPromptEditOutcome::InFlight
    );
}

#[test]
fn remove_racing_turn_claim_has_exactly_one_winner() {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    for n in 0..32 {
        let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
        let control = SessionControlHandle::cancel_only(
            format!("queue_race_{n}"),
            queue.clone(),
            InterruptSignal::new(),
        );
        control
            .enqueue_user_prompt(
                "p".into(),
                "message".into(),
                vec![],
                jcode_agent_runtime::QueuedMessageMode::AfterYield,
                None,
            )
            .unwrap();
        let guard = queue.lock().unwrap();
        let gate = Arc::new(std::sync::Barrier::new(3));
        std::thread::scope(|scope| {
            let remove_control = control.clone();
            let remove_gate = gate.clone();
            let remove = scope.spawn(move || {
                remove_gate.wait();
                remove_control.remove_user_prompt("p", "conn-1").unwrap()
            });
            let claim_control = control.clone();
            let claim_gate = gate.clone();
            let claim = scope.spawn(move || {
                claim_gate.wait();
                claim_control.take_next_user_prompt(false).unwrap()
            });
            gate.wait();
            drop(guard);
            let outcome = remove.join().unwrap();
            let claimed = claim.join().unwrap();
            use crate::protocol::QueuedPromptRemovalOutcome as Outcome;
            assert!(matches!(
                (outcome, claimed),
                (Outcome::Removed, None) | (Outcome::InFlight, Some(_))
            ));
        });
    }
}

#[test]
fn remove_does_not_hide_corrupt_delivery_history() {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let sid = "queue_bad_history";
    let path = crate::session::session_path(sid).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"not a session").unwrap();
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control = SessionControlHandle::cancel_only(sid, queue, InterruptSignal::new());
    assert!(control.remove_user_prompt("p", "conn-1").is_err());
}

#[test]
fn enqueue_does_not_hide_corrupt_delivery_history() {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let sid = "queue_bad_enqueue_history";
    let path = crate::session::session_path(sid).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"not a session").unwrap();
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control = SessionControlHandle::cancel_only(sid, queue.clone(), InterruptSignal::new());
    assert!(
        control
            .enqueue_user_prompt(
                "p".into(),
                "retry".into(),
                vec![],
                jcode_agent_runtime::QueuedMessageMode::AfterYield,
                None,
            )
            .is_err()
    );
    assert!(queue.lock().unwrap().is_empty());
}

#[test]
fn a_held_steer_wakes_waits_only_after_save_cancel_or_disconnect() {
    use jcode_agent_runtime::QueuedMessageMode::{AfterYield, Steer};
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let sid = "session_held_steer";
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control = SessionControlHandle::cancel_only(sid, queue.clone(), InterruptSignal::new());
    crate::incoming_message::bind(sid, &queue);
    control
        .enqueue_user_prompt("p".into(), "follow".into(), vec![], AfterYield, None)
        .unwrap();
    for release in ["save", "cancel", "disconnect"] {
        let watch = crate::incoming_message::watch(sid);
        control.set_user_prompt_editing("p", "owner", true).unwrap();
        control.set_user_prompt_mode("p", Steer, "owner").unwrap();
        assert!(!watch.is_pending(), "an unfinished edit woke a wait");
        match release {
            "save" => {
                control
                    .edit_user_prompt("p", "owner", "edited".into(), vec![], vec![])
                    .unwrap();
            }
            "cancel" => control
                .set_user_prompt_editing("p", "owner", false)
                .unwrap(),
            _ => assert!(crate::incoming_message::release_edits(sid, &queue, "owner")),
        }
        // A delivered notification survives even if the queue changes before polling.
        control
            .set_user_prompt_mode("p", AfterYield, "owner")
            .unwrap();
        assert!(watch.is_pending(), "{release} did not wake the wait");
    }
    crate::incoming_message::forget(sid);
}

#[test]
fn durable_steer_wakes_blocking_wait_but_follow_up_does_not() {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedReloadRecoveryEnv::new();
    let sid = "session_durable_steer_wakeup";
    let queue = Arc::new(std::sync::Mutex::new(Vec::new()));
    let control = SessionControlHandle::cancel_only(sid, queue, InterruptSignal::new());
    let watch = crate::incoming_message::watch(sid);
    control
        .enqueue_user_prompt(
            "follow".into(),
            "later".into(),
            vec![],
            jcode_agent_runtime::QueuedMessageMode::AfterYield,
            None,
        )
        .unwrap();
    assert!(
        !watch.is_pending(),
        "follow-up must not interrupt a blocking wait"
    );
    control
        .enqueue_user_prompt(
            "steer".into(),
            "now".into(),
            vec![],
            jcode_agent_runtime::QueuedMessageMode::Steer,
            None,
        )
        .unwrap();
    assert!(
        watch.is_pending(),
        "durable steer must wake a blocking wait"
    );
    crate::incoming_message::forget(sid);
}
