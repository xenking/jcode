#[test]
fn warm_openai_shortfall_is_not_a_miss_but_real_losses_are() {
    let route = RequestRoute {
        provider: "openai".into(),
        model: "fixture".into(),
        ..RequestRoute::default()
    };
    // Same provider/account, complete matching history. Prior uncached input
    // was already 1,993 tokens, so the 2,377-token shortfall includes only
    // 384 fewer observed reads, not a 2,377-token loss.
    for (read, history, expected_reason) in [
        (112_768, vec![10, 11], None),
        (110_080, vec![10, 11], Some(MissReason::LowRead)),
        (70_016, vec![10, 11], Some(MissReason::LowRead)),
        (112_768, vec![99, 11], Some(MissReason::PrefixChanged)),
    ] {
        let mut monitor = KvCacheMonitor::new();
        monitor.begin_request(route.clone(), sig(&[10]));
        assert!(monitor.finish_request(115_145, Some(113_152)).is_none());
        monitor.begin_request(route.clone(), sig(&history));
        let result = monitor.finish_request_with_prefix(115_190, Some(115_190), Some(read));
        assert_eq!(result.as_ref().map(|notice| notice.reason), expected_reason);
        if let Some(notice) = result {
            assert_eq!(notice.missed_tokens, 115_145 - read);
            assert!(notice.message().contains("KV cache miss"));
        }
    }
}

#[test]
fn provider_switch_uses_the_new_providers_uncached_input() {
    let mut monitor = KvCacheMonitor::new();
    monitor.begin_request(route(), sig(&[10]));
    assert!(monitor.finish_request(205_894, Some(203_137)).is_none());
    monitor.begin_request(
        RequestRoute {
            provider: "openai-oauth".into(),
            model: "fixture".into(),
            ..RequestRoute::default()
        },
        sig(&[10, 11]),
    );
    let miss = monitor
        .finish_request_with_prefix(142_275, Some(142_275), Some(4_352))
        .unwrap();
    assert_eq!(miss.reason, MissReason::ProviderSwitch);
    assert_eq!(
        (miss.expected_tokens, miss.read_tokens, miss.missed_tokens),
        (142_275, 4_352, 137_923)
    );
    let message = miss.message();
    assert!(message.contains("138K tokens uncached"), "{message}");
    assert!(message.contains("caches are not shared"), "{message}");
    assert!(!message.contains("resent"), "{message}");
}

#[test]
fn changed_responses_suffix_does_not_turn_a_warm_tail_into_a_miss() {
    let route = RequestRoute {
        provider: "openai".into(),
        model: "fixture".into(),
        ..RequestRoute::default()
    };
    let snapshot = |item_hashes, suffix| CanonicalInput {
        provider: route.provider.clone(),
        format: "openai_responses_full".into(),
        model: route.model.clone(),
        item_hashes,
        responses_request_only_suffix: Some(suffix),
        system_hash: Some(1),
        tools_hash: Some(2),
        request_options_hash: Some(3),
    };
    let stable: Vec<u64> = (1..=396).collect();
    for (read, expected_miss) in [(294_272, false), (230_000, true)] {
        let mut monitor = KvCacheMonitor::new();
        monitor.begin_request(route.clone(), sig(&[10]));
        monitor.note_canonical_input(snapshot(stable.clone(), vec![500]));
        assert!(monitor.finish_request(295_912, Some(294_272)).is_none());
        monitor.begin_request(route.clone(), sig(&[10, 11]));
        monitor.note_canonical_input(snapshot(
            [stable.clone(), vec![501, 502]].concat(),
            vec![503],
        ));
        let miss = monitor.finish_request_with_prefix(296_212, Some(296_212), Some(read));
        assert_eq!(miss.is_some(), expected_miss);
        if let Some(notice) = miss {
            assert_eq!(notice.wire_suffix_change, Some(396));
            assert_eq!(notice.missed_tokens, 295_912 - read);
            assert!(notice.message().contains("[wire suffix changed]"));
        }
    }
}

#[tokio::test]
async fn low_read_reports_wire_suffix_change_without_blame_or_resend_claim() {
    use jcode_provider_core::fingerprint::{
        capture_canonical_input, log_provider_canonical_input, note_responses_stable_item_count,
    };
    use serde_json::json;

    let route = RequestRoute {
        provider: "openai-oauth".into(),
        model: "fixture".into(),
        ..RequestRoute::default()
    };
    let mut monitor = KvCacheMonitor::new();
    for (items, stable_count, projected, total, read) in [
        (
            vec!["user", "request-only nudge"],
            1,
            vec![10],
            142_275,
            4_352,
        ),
        (
            vec!["user", "assistant", "next user"],
            3,
            vec![10, 11, 12],
            142_566,
            19_968,
        ),
    ] {
        monitor.begin_request(route.clone(), sig(&projected));
        let (_, canonical) = capture_canonical_input(async {
            let body = json!({"input": items});
            log_provider_canonical_input(
                "openai",
                &route.model,
                "openai_responses_full",
                &body,
                body["input"].as_array().unwrap(),
                None,
                None,
                None,
                &[],
            );
            note_responses_stable_item_count(stable_count);
        })
        .await;
        monitor.note_canonical_input(canonical.unwrap());
        let miss = monitor.finish_request_with_prefix(total, Some(total), Some(read));
        if read == 4_352 {
            assert!(miss.is_none());
        } else {
            let miss = miss.unwrap();
            assert_eq!(miss.reason, MissReason::LowRead);
            assert_eq!(miss.missed_tokens, 122_307);
            let message = miss.message();
            assert!(message.contains("[wire suffix changed]"), "{message}");
            assert!(message.contains("stable history"), "{message}");
            assert!(!message.contains("[prefix unchanged]"), "{message}");
            assert!(!message.contains("resent"), "{message}");
        }
    }
}

#[tokio::test]
async fn identifies_drift_in_actual_responses_input_despite_stable_agent_prefix() {
    use jcode_provider_core::fingerprint::{capture_canonical_input, log_provider_canonical_input};
    use serde_json::json;

    let route = RequestRoute {
        provider: "openai".into(),
        model: "gpt-6.2-sol".into(),
        ..RequestRoute::default()
    };
    let mut monitor = KvCacheMonitor::new();
    for (messages, input, read) in [
        (vec![10], vec![json!("user"), json!("ephemeral")], 0),
        (
            vec![10, 11],
            vec![json!("user"), json!("tool result")],
            5_000,
        ),
    ] {
        monitor.begin_request(route.clone(), sig(&messages));
        let (_, canonical) = capture_canonical_input(async {
            let body = json!({"input":input});
            log_provider_canonical_input(
                "openai",
                &route.model,
                "openai_responses_full",
                &body,
                body["input"].as_array().unwrap(),
                None,
                None,
                None,
                &[],
            );
        })
        .await;
        monitor.note_canonical_input(canonical.unwrap());
        let miss = monitor.finish_request(20_000, Some(read));
        if read > 0 {
            let miss = miss.unwrap();
            assert_eq!(miss.reason, MissReason::PrefixChanged);
            assert!(
                miss.detail.contains("canonical input item index 1"),
                "{}",
                miss.detail
            );
        } else {
            assert!(miss.is_none());
        }
    }
}

/// Real incident (2026-12-07 16:48, gpt-6.2-sol): a chained request reported
/// 195,025 input tokens; the request-only recall item then expired, so the next
/// request sent the whole prompt as a fresh frame (166,684 tokens) and read
/// back only 18,560. The request was smaller than the baseline, but 148K of the
/// prefix it still carried was re-billed. A shrink may not excuse that.
#[test]
fn a_smaller_replayed_prompt_that_reads_only_its_head_is_a_cache_miss() {
    let route = RequestRoute {
        provider: "openai".into(),
        model: "fixture".into(),
        ..RequestRoute::default()
    };
    let mut monitor = KvCacheMonitor::new();
    monitor.begin_request(route.clone(), sig(&[10]));
    assert!(monitor.finish_request(195_025, Some(194_176)).is_none());

    monitor.begin_request(route, sig(&[10, 11]));
    let miss = monitor
        .finish_request_with_prefix(195_025, Some(166_684), Some(18_560))
        .expect("the carried prefix was read at 11%, so the rest was re-billed");
    assert_eq!(miss.reason, MissReason::LowRead);
    assert_eq!((miss.expected_tokens, miss.read_tokens), (166_684, 18_560));
    assert_eq!(miss.missed_tokens, 148_124);
    assert!(
        miss.detail
            .contains("current input 166684, previous reusable boundary 195025"),
        "{}",
        miss.detail
    );
}

#[test]
fn smaller_request_reports_counts_without_claiming_common_prefix() {
    let route = RequestRoute {
        provider: "openai".into(),
        model: "fixture".into(),
        ..RequestRoute::default()
    };
    let mut monitor = KvCacheMonitor::new();
    monitor.begin_request(route.clone(), sig(&[10]));
    assert!(monitor.finish_request(370_834, Some(370_048)).is_none());
    monitor.begin_request(route, sig(&[10, 11]));
    let miss = monitor
        .finish_request_with_prefix(370_834, Some(367_934), Some(283_264))
        .unwrap();
    assert_eq!(miss.missed_tokens, 84_670);
    assert!(
        miss.detail.contains("common prefix length is unknown"),
        "{}",
        miss.detail
    );
    assert!(miss.detail.contains("agent signature"), "{}", miss.detail);
    assert!(!miss.message().contains("[prefix unchanged]"));
}

#[test]
fn restored_checkpoint_does_not_claim_wire_comparison_without_capture() {
    let route = RequestRoute {
        provider: "openai".into(),
        model: "fixture".into(),
        ..RequestRoute::default()
    };
    let mut monitor = KvCacheMonitor::new();
    monitor.begin_request(route.clone(), sig(&[10]));
    assert!(monitor.finish_request(370_834, Some(370_048)).is_none());
    let checkpoint = serde_json::to_vec(monitor.baseline.as_ref().unwrap().as_ref()).unwrap();
    let mut restored = KvCacheMonitor::new();
    restored.baseline = Some(Arc::new(serde_json::from_slice(&checkpoint).unwrap()));
    restored.begin_request(route, sig(&[10, 11]));
    let miss = restored
        .finish_request_with_prefix(370_834, Some(367_934), Some(283_264))
        .unwrap();
    assert_eq!(miss.missed_tokens, 84_670);
    assert!(!miss.prefix_unchanged);
    assert!(
        miss.detail
            .contains("provider-input comparison unavailable across restart"),
        "{}",
        miss.detail
    );
}

/// Hugging Face and OpenRouter name the serving upstream only in the response.
/// The request starts with the previous upstream, so the response must update
/// the pending route before classification or a host change reads as a
/// harness prefix edit.
#[test]
fn upstream_reported_in_the_response_classifies_as_upstream_switch() {
    let route = |upstream: &str| RequestRoute {
        provider: "OpenRouter".into(),
        model: "deepseek-ai/DeepSeek-V4.1-Flash-1214".into(),
        upstream_provider: Some(upstream.into()),
        ..RequestRoute::default()
    };
    let mut monitor = KvCacheMonitor::new();
    monitor.begin_request(route("Pearl Research"), sig(&[10, 11]));
    assert!(monitor.finish_request(139_409, Some(137_600)).is_none());

    monitor.begin_request(route("Pearl Research"), sig(&[10, 12, 13]));
    monitor.note_upstream_provider("Parasail");
    let miss = monitor
        .finish_request_with_prefix(142_152, Some(142_152), Some(0))
        .expect("a cold upstream is a miss");
    assert_eq!(miss.reason, MissReason::UpstreamSwitch);
    assert!(!miss.reason.harness_caused());
    assert!(
        miss.detail.contains("Pearl Research -> Parasail"),
        "{}",
        miss.detail
    );

    monitor.begin_request(route("Pearl Research"), sig(&[10, 12, 13, 14]));
    monitor.note_upstream_provider("Parasail");
    assert!(
        monitor
            .finish_request_with_prefix(144_529, Some(144_529), Some(142_080))
            .is_none(),
        "the new upstream is now the baseline"
    );
}

/// Real incident (2026-11-15 07:22Z, claude-opus-5-5): a turn reported
/// prompt_tokens=883966 for a request whose serialized content is ~447K
/// tokens, and the request one second later reported 447092 of its own.
/// The second request was compared against the inflated 883823 baseline and
/// alarmed "KV cache miss [low_read] [prefix unchanged]: ~446K resent".
/// The usage still includes the uncached tail. A near-full read on the
/// smaller input does not warrant a cache-loss warning.
#[test]
fn a_request_smaller_than_an_inflated_baseline_is_not_a_cache_miss() {
    let mut monitor = KvCacheMonitor::new();
    monitor.begin_request(route(), sig(&[10, 11]));
    monitor.finish_request(433_676, Some(430_021));

    monitor.begin_request(route(), sig(&[10, 11, 12]));
    assert_eq!(
        monitor.finish_request_with_prefix(883_823, Some(883_966), Some(871_082)),
        None
    );

    monitor.begin_request(route(), sig(&[10, 11, 12, 13]));
    assert_eq!(
        monitor.finish_request_with_prefix(446_774, Some(447_092), Some(437_406)),
        None,
        "do not turn a 98% read into a cache-loss alarm"
    );

    monitor.begin_request(route(), sig(&[10, 11, 12, 13, 14]));
    let miss = monitor
        .finish_request_with_prefix(9_000, Some(450_000), Some(0))
        .expect("real miss");
    assert_eq!(miss.reason, MissReason::ZeroRead);
}

#[test]
fn shrink_guard_does_not_mask_a_total_miss_on_the_same_prefix() {
    let mut monitor = KvCacheMonitor::new();
    warm(&mut monitor);
    monitor.begin_request(route(), sig(&[10, 11, 12]));
    let miss = monitor
        .finish_request_with_prefix(9_368, Some(52_000), Some(0))
        .expect("miss");
    assert_eq!(miss.reason, MissReason::ZeroRead);
}

#[test]
fn harness_causes_still_report_when_the_request_also_shrank() {
    let mut monitor = KvCacheMonitor::new();
    monitor.begin_request(route(), sig(&[10, 11]));
    monitor.finish_request(400_000, Some(400_000));
    let mut other_model = route();
    other_model.model = "claude-haiku".into();
    monitor.begin_request(other_model, sig(&[10, 11, 12]));
    let miss = monitor
        .finish_request_with_prefix(50_000, Some(52_000), Some(0))
        .expect("model switch");
    assert_eq!(miss.reason, MissReason::ModelSwitch);
}
