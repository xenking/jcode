use jcode_federation_types::{
    OpId,
    governance::{ReplayItem, SeatSelector, TurnStop},
};

use super::Governance;
use super::transcript_emission_tests::{
    Harness, Scripted, Step, await_done, collect_turn, context, harness, insert_member,
    next_transcript, prompt_texts, submit_send, subscribe, text_turn,
};

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn failover_retry_emits_one_completed_turn_and_no_failed_error() {
    let _lock = crate::storage::lock_test_env();
    let provider = Scripted::new(vec![
        Step::Error("HTTP 429: usage_limit_reached".into()),
        text_turn("after fallback", 3, 1),
    ]);
    let h = harness(provider).await;
    std::fs::write(
        h.home.path().join("config.toml"),
        "[agents]\nswarm_model_fallbacks = [\"claude:claude-sonnet-5-5\"]\n",
    )
    .unwrap();
    crate::config::Config::invalidate_cache();
    h.agent.lock().await.mark_swarm_worker().unwrap();
    let selector = SeatSelector {
        swarm: h.swarm,
        seat: h.seat,
    };
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    submit_send(
        &h.gov,
        selector,
        OpId::from_bytes([43; 16]),
        "fail and retry",
    )
    .await;
    let items = collect_turn(&mut reader).await;
    task.abort();
    assert!(
        prompt_texts(&items)
            .iter()
            .any(|text| text.contains("fail and retry"))
    );
    assert!(
        !items
            .iter()
            .any(|item| matches!(item, ReplayItem::TranscriptTurnError { .. }))
    );
    assert_eq!(
        items
            .iter()
            .filter(|item| matches!(item, ReplayItem::TranscriptTurnEnd { .. }))
            .count(),
        1
    );
    assert!(items.iter().any(|item| matches!(
        item,
        ReplayItem::TranscriptTurnEnd {
            stop_reason: TurnStop::Completed,
            ..
        }
    )));
    assert!(items.iter().any(|item| matches!(
        item,
        ReplayItem::TranscriptMessage { text, .. } if text == "after fallback"
    )));
    let usage_model = items.iter().find_map(|item| match item {
        ReplayItem::TranscriptUsage { model, .. } => model.clone(),
        _ => None,
    });
    assert!(
        usage_model
            .as_deref()
            .is_some_and(|model| model.contains("claude-sonnet-5-5")),
        "{usage_model:?}"
    );
    drop(h.agent);
}

#[cfg(unix)]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn second_pending_append_failure_survives_restart_and_writes_its_own_gap() {
    use std::os::unix::fs::PermissionsExt;
    let _lock = crate::storage::lock_test_env();
    let provider = Scripted::new(vec![
        text_turn("lost one", 1, 1),
        text_turn("kept", 2, 2),
        text_turn("lost again", 3, 3),
        text_turn("kept again", 4, 4),
    ]);
    let mut h = harness(provider).await;
    let selector = SeatSelector {
        swarm: h.swarm,
        seat: h.seat,
    };
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    let journal = h
        .home
        .path()
        .join("governance")
        .join("transcript")
        .join(format!("{}.jsonl", h.swarm.0));
    std::fs::create_dir(&journal).unwrap();
    submit_send(&h.gov, selector, OpId::from_bytes([44; 16]), "first loss").await;
    await_done(&mut h.events).await;
    std::fs::remove_dir(&journal).unwrap();
    submit_send(&h.gov, selector, OpId::from_bytes([45; 16]), "kept").await;
    await_done(&mut h.events).await;
    let first = collect_turn(&mut reader).await;
    assert!(
        first
            .iter()
            .any(|item| matches!(item, ReplayItem::TranscriptGap { .. }))
    );
    std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o400)).unwrap();
    submit_send(&h.gov, selector, OpId::from_bytes([46; 16]), "second loss").await;
    await_done(&mut h.events).await;
    std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o600)).unwrap();
    task.abort();
    let _ = task.await;
    drop(reader);
    let Harness {
        home,
        agent,
        sessions,
        gov,
        swarm,
        seat,
        session,
        ..
    } = h;
    drop(gov);
    super::transcript::reset_for_test();
    let gov = Governance::open(home.path(), sessions, context()).unwrap();
    let mut events = insert_member(&gov, &session).await;
    let (mut reader, task) = subscribe(&gov, &session, swarm).await;
    let mut retained = Vec::new();
    for _ in 0..5 {
        retained.push(next_transcript(&mut reader).await);
    }
    assert!(
        retained
            .iter()
            .any(|item| matches!(item, ReplayItem::TranscriptGap { .. }))
    );
    submit_send(
        &gov,
        SeatSelector { swarm, seat },
        OpId::from_bytes([47; 16]),
        "kept again",
    )
    .await;
    await_done(&mut events).await;
    assert!(matches!(
        next_transcript(&mut reader).await,
        ReplayItem::TranscriptGap { .. }
    ));
    let second = collect_turn(&mut reader).await;
    task.abort();
    assert!(
        prompt_texts(&second)
            .iter()
            .any(|text| text.contains("kept again"))
    );
    drop(agent);
}
