use jcode_federation_types::{
    OpId,
    governance::{ReplayItem, SeatSelector, TurnStop},
};

use super::transcript_emission_tests::{
    Scripted, Step, collect_turn, harness, prompt_texts, submit_send, subscribe, text_turn,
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
    assert!(
        items
            .iter()
            .any(|item| matches!(item, ReplayItem::TranscriptUsage { .. }))
    );
    drop(h.agent);
}
