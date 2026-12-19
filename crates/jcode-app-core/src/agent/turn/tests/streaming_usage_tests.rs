use jcode_session_types::SpawnAttemptCost;

use super::*;

#[test]
fn swarm_workers_are_ledgered_and_other_debug_sessions_are_not() {
    let _env = jcode_base::storage::lock_test_env();
    let _unset = jcode_env::EnvVarGuard::remove("JCODE_TEST_SESSION");
    let mut session = crate::session::Session::create(None, None);
    assert!(records_request_usage(&session), "a root session");
    session.set_debug(true);
    assert!(!records_request_usage(&session), "a debug session");
    session.mark_swarm_worker();
    assert!(records_request_usage(&session), "a debug swarm worker");
}

#[test]
fn openai_usage_is_priced_against_the_served_model_and_credential() {
    let mut attempt = AttemptAccounting {
        provider: "openai".into(),
        model: "gpt-6.1-terra".into(),
        api_method: "openai-oauth".into(),
        metered_source: None,
        routed_account: None,
        estimated_input_tokens: 300_000,
    };
    let usage = ObservedStreamUsage {
        provider: "openai".into(),
        model: attempt.model.clone(),
        counters: [Some(29_063), Some(59), Some(4_224), Some(0)],
        input_includes_cache: None,
    };
    let rate = AttemptRateDetails::default();
    assert_eq!(
        usage.price(&attempt, Some("gpt-6.2-sol"), &rate),
        (29_063, 59, SpawnAttemptCost::ApiEquivalent(50_691))
    );
    attempt.metered_source = Some("openai:api-key".into());
    assert_eq!(
        usage.price(&attempt, Some("gpt-6.2-sol"), &rate),
        (29_063, 59, SpawnAttemptCost::Metered(50_691))
    );
}

#[test]
fn claude_usage_prices_cache_reads_and_writes_outside_fresh_input() {
    let usage = ObservedStreamUsage {
        provider: "anthropic".into(),
        model: "claude-opus-5-5".into(),
        counters: [Some(4), Some(208), Some(0), Some(42_090)],
        input_includes_cache: None,
    };
    let attempt = AttemptAccounting {
        provider: "anthropic".into(),
        model: usage.model.clone(),
        api_method: "claude-oauth".into(),
        metered_source: None,
        routed_account: None,
        estimated_input_tokens: 1,
    };
    let rate = AttemptRateDetails {
        tier: None,
        long_cache_writes: Some(0),
    };
    assert_eq!(
        usage.price(&attempt, None, &rate),
        (42_094, 208, SpawnAttemptCost::ApiEquivalent(214_626))
    );
}

#[test]
fn response_model_metadata_is_late_bound_and_cleared_between_attempts() {
    let mut reports = Vec::new();
    {
        let mut recorder = StreamUsageRecorder {
            session_id: "session".into(),
            observed: None,
            resolved_model: None,
            rate: AttemptRateDetails::default(),
            attempt: None,
            ledger: None,
            permit: None,
            emit: |_: &str, _: &str, requested: &str, resolved: Option<&str>, counts| {
                reports.push((requested.to_string(), resolved.map(str::to_string), counts));
            },
        };
        recorder.observe("openrouter", "high", [Some(20), Some(2), None, None]);
        recorder.resolve_model("anthropic/claude-future-99".into());
        recorder.finish();
        // No metadata on the fallback attempt must not reuse the old ID.
        recorder.observe("openrouter", "high", [Some(30), Some(3), None, None]);
        recorder.finish();
        // Nor can a metadata-only attempt leak into the next response.
        recorder.resolve_model("failed-metadata-only".into());
        recorder.finish();
        recorder.observe("openrouter", "coder", [Some(40), Some(4), None, None]);
        recorder.resolve_model("actual-coder".into());
        recorder.resolve_model("\n\0".into());
        recorder.resolve_model("x".repeat(257));
        // Drop persists the last response with its valid metadata.
    }
    assert_eq!(reports.len(), 3);
    assert_eq!(reports[0].0, "high");
    assert_eq!(reports[0].1.as_deref(), Some("anthropic/claude-future-99"));
    assert_eq!(reports[1].1, None);
    assert_eq!(reports[2].0, "coder");
    assert_eq!(reports[2].1.as_deref(), Some("actual-coder"));
    assert_eq!(reports[2].2, [Some(40), Some(4), None, None]);
}

#[test]
fn metadata_without_usage_does_not_invent_a_report() {
    let mut recorder = StreamUsageRecorder {
        session_id: "session".into(),
        observed: None,
        resolved_model: None,
        rate: AttemptRateDetails::default(),
        attempt: None,
        ledger: None,
        permit: None,
        emit: |_: &str, _: &str, _: &str, _: Option<&str>, _| panic!("metadata is not usage"),
    };
    recorder.resolve_model("actual-model".into());
}

#[test]
fn cumulative_usage_is_emitted_once_with_observed_fallback_identity() {
    let mut reports = Vec::new();
    {
        let mut recorder = StreamUsageRecorder {
            session_id: "worker-session".to_string(),
            observed: None,
            resolved_model: None,
            rate: AttemptRateDetails::default(),
            attempt: None,
            ledger: None,
            permit: None,
            emit: |session: &str, provider: &str, model: &str, _: Option<&str>, counts| {
                reports.push((
                    session.to_string(),
                    provider.to_string(),
                    model.to_string(),
                    counts,
                ));
            },
        };
        recorder.observe("anthropic", "requested", [Some(10), Some(1), None, None]);
        recorder.observe(
            "anthropic",
            "served-fallback",
            [Some(10), Some(5), Some(100), None],
        );
        recorder.finish();
        recorder.finish();
    }
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].0, "worker-session");
    assert_eq!(reports[0].2, "served-fallback");
    assert_eq!(reports[0].3, [Some(10), Some(5), Some(100), None]);
}

#[test]
fn error_exit_preserves_cached_only_usage_without_inventing_unreported_tokens() {
    let mut reports = Vec::new();
    let result: Result<(), ()> = {
        let mut recorder = StreamUsageRecorder {
            session_id: "worker-session".to_string(),
            observed: None,
            resolved_model: None,
            rate: AttemptRateDetails::default(),
            attempt: None,
            ledger: None,
            permit: None,
            emit: |_: &str, _: &str, _: &str, _: Option<&str>, counts| reports.push(counts),
        };
        recorder.observe("anthropic", "model", [None, None, None, Some(20)]);
        Err(())
    };
    assert!(result.is_err());
    assert_eq!(reports, vec![[None, None, None, Some(20)]]);
    {
        let _unobserved = StreamUsageRecorder {
            session_id: "worker-session".to_string(),
            observed: None,
            resolved_model: None,
            rate: AttemptRateDetails::default(),
            attempt: None,
            ledger: None,
            permit: None,
            emit: |_: &str, _: &str, _: &str, _: Option<&str>, _| {
                panic!("invented unreported usage")
            },
        };
    }
}

#[tokio::test]
async fn aborting_a_stream_task_preserves_already_observed_usage() {
    let reports = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = reports.clone();
    let (ready, observed) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let mut recorder = StreamUsageRecorder {
            session_id: "worker-session".to_string(),
            observed: None,
            resolved_model: None,
            rate: AttemptRateDetails::default(),
            attempt: None,
            ledger: None,
            permit: None,
            emit: move |_: &str, _: &str, _: &str, _: Option<&str>, counts| {
                captured.lock().unwrap().push(counts)
            },
        };
        recorder.observe(
            "openai",
            "served-model",
            [Some(100), Some(7), Some(90), None],
        );
        ready.send(()).unwrap();
        std::future::pending::<()>().await;
        recorder.finish();
    });
    observed.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(
        *reports.lock().unwrap(),
        vec![[Some(100), Some(7), Some(90), None]]
    );
}
