use super::*;
use async_trait::async_trait;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone)]
struct CompactionCacheProvider {
    calls: Arc<AtomicUsize>,
    compaction_after_usage: bool,
    discard_compaction: bool,
}

#[derive(Clone)]
struct RequestUsageProvider;

#[async_trait]
impl Provider for RequestUsageProvider {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<crate::provider::EventStream> {
        let usage = |input, output, read, write| {
            Ok(StreamEvent::TokenUsage {
                input_tokens: Some(input),
                output_tokens: Some(output),
                cache_read_input_tokens: read,
                cache_creation_input_tokens: write,
            })
        };
        Ok(Box::pin(futures::stream::iter([
            usage(900, 2, Some(800), Some(5)),
            Ok(StreamEvent::RetryRollback { attempt: 1, max: 2 }),
            usage(100, 0, Some(0), None),
            usage(100, 3, Some(0), None),
            usage(100, 5, Some(0), None),
            Ok(StreamEvent::ResolvedModel {
                model: "served-model".into(),
            }),
            Ok(StreamEvent::TextDelta("answer".into())),
            Ok(StreamEvent::MessageEnd {
                stop_reason: Some("end_turn".into()),
            }),
        ])))
    }

    fn name(&self) -> &str {
        "openai"
    }

    fn model(&self) -> String {
        "configured-model".into()
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

#[tokio::test]
async fn request_usage_counts_completed_calls_not_stream_snapshots() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let provider: Arc<dyn Provider> = Arc::new(RequestUsageProvider);
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new(provider, registry);
    let (tx, mut rx) = mpsc::unbounded_channel();
    for text in ["first", "second"] {
        agent.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: text.into(),
                cache_control: None,
            }],
        );
        agent.run_turn_streaming_mpsc(tx.clone()).await.unwrap();
    }
    let mut ids = Vec::new();
    let mut snapshots = 0;
    while let Ok(event) = rx.try_recv() {
        match event {
            ServerEvent::TokenUsage { .. } => snapshots += 1,
            ServerEvent::RequestUsage {
                session_id,
                request_id,
                provider,
                model,
                input,
                output,
                cache_read_input,
                cache_creation_input,
                ..
            } => {
                assert_eq!(session_id, agent.session.id());
                assert!(!request_id.is_empty());
                assert_eq!(provider, "openai");
                assert_eq!(model, "served-model");
                assert_eq!((input, output), (Some(100), Some(5)));
                assert_eq!((cache_read_input, cache_creation_input), (Some(0), None));
                ids.push(request_id);
            }
            _ => {}
        }
    }
    assert!(snapshots > 2, "legacy consumers still receive snapshots");
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1], "equal counters are not duplicate requests");

    let stats = jcode_base::request_usage::stats(&jcode_usage_types::UsageStatsQuery {
        session_ids: vec![agent.session.id().into()],
        group_by_session: true,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        stats.total.requests, 4,
        "each retry is a distinct response; snapshots are not"
    );
    assert_eq!(stats.total.input_tokens, 390);
    assert_eq!(stats.total.output_tokens, 14);
    assert_eq!(stats.total.cache_read_tokens, 1600);
    assert_eq!(stats.total.cache_write_tokens, 10);
    assert_eq!(stats.total.cache_write_reported_requests, 2);
    assert_eq!(stats.total.cache_hit_ratio, Some(1600.0 / 1990.0));
    assert_eq!(stats.by_session[0].model, "served-model");
    assert_eq!(stats.by_session[0].totals, stats.total);
    assert!(
        stats
            .by_model
            .iter()
            .any(|row| row.model == "configured-model" && row.totals.cache_read_tokens == 1600)
    );
}

#[derive(Clone)]
struct ReconnectCacheProvider {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Provider for ReconnectCacheProvider {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<crate::provider::EventStream> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let mut events = vec![
            Ok(StreamEvent::TokenUsage {
                input_tokens: Some(if call == 0 { 138_204 } else { 140_000 }),
                output_tokens: Some(5),
                cache_read_input_tokens: Some(if call == 0 { 130_000 } else { 89_088 }),
                cache_creation_input_tokens: None,
            }),
            Ok(StreamEvent::TextDelta("answer".into())),
            Ok(StreamEvent::MessageEnd {
                stop_reason: Some("end_turn".into()),
            }),
        ];
        if call == 1 {
            events.push(Ok(StreamEvent::WebSocketReconnected));
        }
        Ok(Box::pin(futures::stream::iter(events)))
    }

    fn name(&self) -> &str {
        "openai"
    }
    fn model(&self) -> String {
        "cache-reconnect-test".into()
    }
    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

#[tokio::test]
async fn reconnect_context_is_only_on_the_associated_cache_miss() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let provider: Arc<dyn Provider> = Arc::new(ReconnectCacheProvider {
        calls: Arc::new(AtomicUsize::new(0)),
    });
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new(provider, registry);
    let (tx, mut rx) = mpsc::unbounded_channel();
    for index in 0..3 {
        agent.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: format!("synthetic turn {index}"),
                cache_control: None,
            }],
        );
        agent.run_turn_streaming_mpsc(tx.clone()).await.unwrap();
        let misses: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|event| {
                if let ServerEvent::KvCacheMiss {
                    reason,
                    expected_tokens,
                    read_tokens,
                    missed_tokens,
                    documented_cause,
                    message,
                    ..
                } = event
                {
                    Some((
                        reason,
                        expected_tokens,
                        read_tokens,
                        missed_tokens,
                        documented_cause,
                        message,
                    ))
                } else {
                    None
                }
            })
            .collect();
        if index == 0 {
            assert!(misses.is_empty());
        } else {
            let (reason, expected, read, missed, cause, message) = &misses[0];
            let expected_reason = if index == 1 {
                "after_websocket_reconnect"
            } else {
                "low_read"
            };
            assert_eq!(reason, expected_reason);
            assert_eq!(*read, 89_088);
            assert_eq!(*missed, expected - read);
            assert_eq!(*cause, None);
            assert_eq!(message.contains("[after WebSocket reconnect]"), index == 1);
            if index == 1 {
                assert_eq!((*expected, *missed), (138_204, 49_116));
            }
        }
    }
}

#[async_trait]
impl Provider for CompactionCacheProvider {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<crate::provider::EventStream> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        // The second request does not shrink: a request that carries fewer
        // tokens than the baseline is a content drop, not a cache miss, so the
        // fixture keeps the prefix size while still reading nothing.
        let mut events = vec![Ok(StreamEvent::TokenUsage {
            input_tokens: Some(if call == 0 { 216_517 } else { 216_000 }),
            output_tokens: Some(5),
            cache_read_input_tokens: Some(if call == 0 { 216_064 } else { 0 }),
            cache_creation_input_tokens: None,
        })];
        if call == 1 {
            let compaction = Ok(StreamEvent::Compaction {
                trigger: "openai_native_auto".into(),
                pre_tokens: None,
                openai_encrypted_content: Some("test-encrypted-compaction".into()),
            });
            if self.compaction_after_usage {
                events.push(compaction);
            } else {
                events.insert(0, compaction);
            }
            if self.discard_compaction {
                events.push(Ok(StreamEvent::RetryRollback { attempt: 1, max: 2 }));
                events.push(Ok(StreamEvent::TokenUsage {
                    input_tokens: Some(216_000),
                    output_tokens: Some(5),
                    cache_read_input_tokens: Some(0),
                    cache_creation_input_tokens: None,
                }));
            }
        }
        events.push(Ok(StreamEvent::TextDelta("answer".into())));
        events.push(Ok(StreamEvent::MessageEnd {
            stop_reason: Some("end_turn".into()),
        }));
        Ok(Box::pin(futures::stream::iter(events)))
    }

    fn name(&self) -> &str {
        "openai"
    }

    fn model(&self) -> String {
        "cache-compaction-test".into()
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

#[tokio::test]
async fn compaction_poll_applies_a_finished_task_with_its_new_tail() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let provider = Arc::new(CompactionCacheProvider {
        calls: Default::default(),
        compaction_after_usage: false,
        discard_compaction: false,
    });
    let mut agent = Agent::new(provider.clone(), Registry::empty());
    agent.session.use_external_store();
    for _ in 0..96 {
        agent.add_message(Role::User, Message::user("history").content);
    }
    let compaction = agent.registry.compaction();
    {
        let mut manager = compaction.try_write().unwrap();
        manager.set_budget(10_000);
        manager.update_observed_input_tokens(9_000);
        manager
            .force_compact_with(agent.session.provider_messages(), provider)
            .unwrap();
    }
    agent.add_message(Role::User, Message::user("after cutoff").content);
    let event = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(event) = agent.poll_compaction_completion_event() {
                break event;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        event.active_messages,
        Some(crate::compaction::RECENT_TURNS_TO_KEEP + 1)
    );
    assert_eq!(agent.session.compaction().unwrap().summary_text, "answer");
    assert!(agent.poll_compaction_completion_event().is_none());
}

#[tokio::test]
async fn native_compaction_cache_refresh_is_classified_before_compaction_is_announced() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    for (compaction_after_usage, discard_compaction) in
        [(false, false), (true, false), (true, true)]
    {
        let provider: Arc<dyn Provider> = Arc::new(CompactionCacheProvider {
            calls: Arc::new(AtomicUsize::new(0)),
            compaction_after_usage,
            discard_compaction,
        });
        let registry = Registry::new(provider.clone()).await;
        let mut agent = Agent::new(provider, registry);
        agent.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: "warm cache".into(),
                cache_control: None,
            }],
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        agent.run_turn_streaming_mpsc(tx.clone()).await.unwrap();
        while rx.try_recv().is_ok() {}
        agent.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: "continue".into(),
                cache_control: None,
            }],
        );
        agent.run_turn_streaming_mpsc(tx).await.unwrap();
        let mut usage_events = Vec::new();
        let mut post_size = None;
        let mut refresh_seen = false;
        let mut compaction_seen = false;
        while let Ok(event) = rx.try_recv() {
            match event {
                ServerEvent::TokenUsage { input, output, .. } => {
                    usage_events.push((input, output));
                }
                ServerEvent::KvCacheMiss {
                    reason,
                    harness_caused,
                    expected_tokens,
                    read_tokens,
                    documented_cause,
                    message,
                    ..
                } => {
                    assert_eq!(
                        reason,
                        if discard_compaction {
                            "zero_read"
                        } else {
                            "compaction"
                        }
                    );
                    assert!(!harness_caused);
                    assert_eq!(expected_tokens, 216_517);
                    assert_eq!(read_tokens, 0);
                    if discard_compaction {
                        assert_eq!(documented_cause, None);
                        assert!(message.starts_with("KV cache miss"));
                    } else {
                        assert_eq!(
                            documented_cause.as_deref(),
                            Some("provider_auto_compaction")
                        );
                        assert!(message.starts_with("KV cache refresh"));
                    }
                    refresh_seen = true;
                }
                ServerEvent::Compaction {
                    trigger,
                    pre_tokens,
                    post_tokens,
                    tokens_saved,
                    summary_chars,
                    ..
                } => {
                    assert_eq!(trigger, "openai_native_auto");
                    let pre = pre_tokens.expect("measured pre-compaction size");
                    assert_eq!(pre, 216_517 + 5);
                    let post = post_tokens.expect("local post-compaction estimate");
                    assert_eq!(usage_events, [(216_000, 5)]);
                    post_size = Some(post);
                    assert_ne!(pre, 216_000, "response input is not a pre-compaction count");
                    assert_eq!(tokens_saved, Some(pre.saturating_sub(post)));
                    assert_eq!(summary_chars, None);
                    assert!(
                        refresh_seen,
                        "usage classification precedes compaction application"
                    );
                    compaction_seen = true;
                }
                _ => {}
            }
        }
        assert!(
            refresh_seen,
            "completed request must classify its zero read"
        );
        let second = if discard_compaction {
            (216_000, 5)
        } else {
            (post_size.expect("context update after compaction"), 0)
        };
        assert_eq!(usage_events, [(216_000, 5), second]);
        assert_eq!(compaction_seen, !discard_compaction);
    }
}

/// Replays the 2026-10-19 incident: a 429 on account `claude-fox` failed the
/// turn over to `claude-otter` with the same model. The new account read 0
/// cached tokens, which used to be reported as an unexplained zero read.
#[derive(Clone)]
struct AccountFailoverProvider {
    calls: Arc<AtomicUsize>,
    account: Arc<std::sync::Mutex<String>>,
    sizes: Arc<std::sync::Mutex<Vec<usize>>>,
    warm_usage: Option<u64>,
}

#[async_trait]
impl Provider for AccountFailoverProvider {
    async fn complete(
        &self,
        messages: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<crate::provider::EventStream> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        self.sizes
            .lock()
            .unwrap()
            .push(crate::test_tokens::request_tokens(
                crate::message::TokenFamily::Anthropic,
                messages,
            ));
        let (read, write) = if call == 0 { (33_000, 96) } else { (0, 39_721) };
        Ok(Box::pin(futures::stream::iter(vec![
            Ok(StreamEvent::TokenUsage {
                input_tokens: Some(if call == 0 {
                    self.warm_usage.map_or(483, |tokens| tokens - read - write)
                } else {
                    483
                }),
                output_tokens: Some(5),
                cache_read_input_tokens: Some(read),
                cache_creation_input_tokens: Some(write),
            }),
            Ok(StreamEvent::TextDelta("answer".into())),
            Ok(StreamEvent::MessageEnd {
                stop_reason: Some("end_turn".into()),
            }),
        ])))
    }

    fn name(&self) -> &str {
        "claude"
    }

    fn model(&self) -> String {
        "claude-opus-5-5".into()
    }

    fn supports_compaction(&self) -> bool {
        self.warm_usage.is_some()
    }

    fn active_resolved_credential(&self) -> Option<jcode_provider_core::ResolvedCredential> {
        Some(jcode_provider_core::ResolvedCredential::Oauth)
    }

    fn oauth_account_label(&self) -> Option<String> {
        Some(self.account.lock().unwrap().clone())
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

async fn run_account_turns(switch_account: bool) -> Vec<ServerEvent> {
    let account = Arc::new(std::sync::Mutex::new("claude-fox".to_string()));
    let provider: Arc<dyn Provider> = Arc::new(AccountFailoverProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        account: account.clone(),
        sizes: Arc::default(),
        warm_usage: None,
    });
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new(provider, registry);
    let (tx, mut rx) = mpsc::unbounded_channel();
    for (index, text) in ["warm cache", "continue"].into_iter().enumerate() {
        if index == 1 && switch_account {
            *account.lock().unwrap() = "claude-otter".into();
            agent.session.apply_route(crate::session::Route {
                route_api_method: Some("claude-oauth@claude-otter".into()),
                ..agent.session.route()
            });
        }
        agent.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: text.into(),
                cache_control: None,
            }],
        );
        agent.run_turn_streaming_mpsc(tx.clone()).await.unwrap();
    }
    let mut misses = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if matches!(event, ServerEvent::KvCacheMiss { .. }) {
            misses.push(event);
        }
    }
    misses
}

#[tokio::test]
async fn cold_route_switch_compacts_when_only_the_oauth_account_changes() {
    check_cold_account_switch(None).await;
}

#[tokio::test]
async fn cold_route_switch_recovers_when_previous_usage_undercounts_replay() {
    check_cold_account_switch(Some(137_804)).await;
}

async fn check_cold_account_switch(previous_usage: Option<u64>) {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let account = Arc::new(std::sync::Mutex::new("claude-fox".to_string()));
    let sizes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = Arc::new(AccountFailoverProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        account: account.clone(),
        sizes: sizes.clone(),
        warm_usage: previous_usage,
    });
    let mut agent = Agent::new(provider, Registry::empty());
    for i in 0..24 {
        agent.add_message(
            if i % 2 == 0 {
                Role::User
            } else {
                Role::Assistant
            },
            Message::user(&format!("Turn {i}: {}", "old context ".repeat(3_000)))
                .content
                .to_vec(),
        );
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    agent.run_turn_streaming_mpsc(tx.clone()).await.unwrap();
    *account.lock().unwrap() = "claude-otter".into();
    agent.session.apply_route(crate::session::Route {
        route_api_method: Some("claude-oauth@claude-otter".into()),
        ..agent.session.route()
    });
    agent.reset_provider_session();
    agent.add_message(Role::User, Message::user("continue").content.to_vec());
    agent.run_turn_streaming_mpsc(tx).await.unwrap();
    let sizes = sizes.lock().unwrap();
    assert_eq!(
        sizes.len(),
        2,
        "compaction must not send a provider request"
    );
    assert!(sizes[0] > 200_000 && sizes[1] < 150_000, "{sizes:?}");
    assert!(std::iter::from_fn(|| rx.try_recv().ok()).any(|event| matches!(event,
        ServerEvent::Compaction { divider: Some(copy), .. } if copy.contains("cache is not shared across accounts")
    )));
}

#[tokio::test]
async fn cold_route_switch_sends_a_protected_turn_that_fits_the_model() {
    check_cold_route_protected_turn(None).await;
}

#[tokio::test]
async fn cold_route_switch_explains_when_a_protected_turn_cannot_fit() {
    check_cold_route_protected_turn(Some(160_000)).await;
}

async fn check_cold_route_protected_turn(cap: Option<usize>) {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let sizes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = Arc::new(AccountFailoverProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        account: Arc::new(std::sync::Mutex::new("claude-otter".into())),
        sizes: sizes.clone(),
        warm_usage: None,
    });
    let mut agent = Agent::new(provider, Registry::empty());
    agent.set_context_cap(cap).await.unwrap();
    let mut previous = agent.request_cache_domain();
    previous.account = Some("claude-fox".into());
    agent
        .session
        .set_last_provider_cache_domain_for_tests(Some(previous));
    let prompt =
        crate::test_tokens::text_of_tokens(crate::message::TokenFamily::Anthropic, 175_000);
    agent.add_message(Role::User, Message::user(&prompt).content.to_vec());
    let (tx, _) = mpsc::unbounded_channel();
    let result = agent.run_turn_streaming_mpsc(tx).await;
    let sizes = sizes.lock().unwrap();
    if let Some(cap) = cap {
        let error = result.unwrap_err().to_string();
        assert!(sizes.is_empty(), "{sizes:?}");
        assert!(error.contains(&format!("budget {cap}")), "{error}");
        assert!(error.contains("Shorten the latest message"), "{error}");
        return;
    }
    result.unwrap();
    assert_eq!(sizes.len(), 1, "{sizes:?}");
    assert!(
        sizes[0] > 150_000,
        "the latest message must not be trimmed: {sizes:?}"
    );
}

#[tokio::test]
async fn account_failover_miss_names_both_accounts_with_readable_counts() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let misses = run_account_turns(true).await;
    assert_eq!(misses.len(), 1, "{misses:?}");
    let ServerEvent::KvCacheMiss {
        reason,
        harness_caused,
        missed_tokens,
        expected_tokens,
        read_tokens,
        message,
        ..
    } = &misses[0]
    else {
        unreachable!()
    };
    eprintln!("account failover notice: {message}");
    assert_eq!(reason, "account_switch");
    assert!(!harness_caused);
    assert_eq!(
        (*expected_tokens, *read_tokens, *missed_tokens),
        (33_096, 0, 33_096)
    );
    assert!(message.contains("[account_switch]"), "{message}");
    assert!(message.contains("claude-fox -> claude-otter"), "{message}");
    assert!(message.contains("~33.1K tokens resent"), "{message}");
    assert!(!message.contains("33096"), "raw count leaked: {message}");
}

#[tokio::test]
async fn same_account_zero_read_explains_what_was_ruled_out() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let misses = run_account_turns(false).await;
    assert_eq!(misses.len(), 1, "{misses:?}");
    let ServerEvent::KvCacheMiss {
        reason, message, ..
    } = &misses[0]
    else {
        unreachable!()
    };
    eprintln!("same-account zero read notice: {message}");
    assert_eq!(reason, "zero_read");
    assert!(
        message.contains("read 0 against a 33.1K-token comparison boundary"),
        "{message}"
    );
    assert!(message.contains("after the previous call"), "{message}");
    assert!(
        message.contains("no detected change to provider, model, account"),
        "{message}"
    );
}
