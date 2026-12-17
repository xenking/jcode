//! Context breakdown and compaction as seen through the provider request.

use super::*;
use async_trait::async_trait;

struct HomeGuard(Option<std::ffi::OsString>);

impl HomeGuard {
    fn new() -> (Self, tempfile::TempDir) {
        let previous = jcode_env::var_os("JCODE_HOME");
        let home = tempfile::tempdir().unwrap();
        crate::env::set_var("JCODE_HOME", home.path());
        crate::config::Config::invalidate_cache();
        (Self(previous), home)
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        if let Some(previous) = &self.0 {
            crate::env::set_var("JCODE_HOME", previous);
        } else {
            crate::env::remove_var("JCODE_HOME");
        }
        crate::config::Config::invalidate_cache();
    }
}

#[derive(Clone)]
struct NativeCompactionOccupancyProvider;

#[async_trait]
impl Provider for NativeCompactionOccupancyProvider {
    async fn complete(
        &self,
        _messages: &[Message],
        _tools: &[ToolDefinition],
        _system: &str,
        _resume_session_id: Option<&str>,
    ) -> Result<EventStream> {
        Ok(Box::pin(futures::stream::iter(vec![
            Ok(StreamEvent::TokenUsage {
                input_tokens: Some(402_000),
                output_tokens: Some(5),
                cache_read_input_tokens: Some(0),
                cache_creation_input_tokens: None,
            }),
            Ok(StreamEvent::Compaction {
                trigger: "openai_native".into(),
                pre_tokens: Some(402_000),
                openai_encrypted_content: Some("enc_restart_occupancy".into()),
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

    fn supports_compaction(&self) -> bool {
        true
    }

    fn uses_jcode_compaction(&self) -> bool {
        false
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

/// A native compaction at 402k→25k must leave a stored replay event. Without
/// it a cold restart replays the pre-compaction prompt usage, and clients show
/// 402k until the next provider call.
#[tokio::test]
async fn a_cold_restart_keeps_the_native_post_compaction_occupancy() {
    let _lock = crate::storage::lock_test_env();
    let (_home, _dir) = HomeGuard::new();
    let provider: Arc<dyn Provider> = Arc::new(NativeCompactionOccupancyProvider);
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new(provider, registry);
    let session_id = agent.session_id().to_string();
    for turn in 0..8 {
        agent.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: format!("turn {turn} {}", "x".repeat(200)),
                cache_control: None,
            }],
        );
        agent.add_message(
            Role::Assistant,
            vec![ContentBlock::Text {
                text: format!("reply {turn}"),
                cache_control: None,
            }],
        );
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    agent.run_turn_streaming_mpsc(tx).await.unwrap();
    let mut post_tokens = None;
    while let Ok(event) = rx.try_recv() {
        if let ServerEvent::Compaction {
            post_tokens: post, ..
        } = event
        {
            post_tokens = post;
        }
    }
    let post_tokens = post_tokens.expect("native compaction reports a post size");
    assert!(post_tokens < 402_000, "fixture must shrink: {post_tokens}");

    // A cold restart: only the saved session is available.
    drop(agent);
    let saved = Session::load(&session_id).expect("session reload");
    assert_eq!(
        saved.context_occupancy_tokens(),
        Some(post_tokens),
        "the replayed occupancy must describe the compacted prompt"
    );
    assert!(
        saved.replay_events().iter().any(|event| matches!(
            &event.kind,
            crate::session::StoredReplayEventKind::Compaction {
                post_tokens: Some(stored),
                ..
            } if *stored == post_tokens
        )),
        "the native compaction divider must be part of the saved replay log"
    );
}

#[tokio::test]
async fn context_breakdown_counts_only_outbound_snapcompact_checkpoint() {
    assert_snapcompact_breakdown(true).await;
    assert_snapcompact_breakdown(false).await;
}

async fn assert_snapcompact_breakdown(supports_images: bool) {
    let provider: Arc<dyn Provider> = Arc::new(ArchiveReplayProvider {
        images: supports_images,
    });
    let mut agent = Agent::new(provider, Registry::empty());
    agent.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "live tail".into(),
            cache_control: None,
        }],
    );
    agent
        .session
        .adopt_compaction(Some(crate::session::StoredCompactionState {
            summary_text: "archive".into(),
            plan_context: None,
            openai_encrypted_content: None,
            snapcompact: Some(jcode_message_types::SnapcompactArchive {
                source: "history".into(),
                pages: (0..74).map(|i| format!("page{i}")).collect(),
                index: "[message 0, page 1 | user] old fact\n".into(),
                decisions: "projected decision".into(),
                deferred_decisions: "not sent".repeat(1_024),
                page_ranges: Vec::new(),
                render_key: String::new(),
            }),
            covers_up_to_turn: 0,
            original_turn_count: 0,
            compacted_count: 0,
        }));
    agent.seed_compaction_from_session();
    let (request, event) = agent.messages_for_provider(None).await.unwrap();
    assert!(event.is_none());
    let images: Vec<_> = request
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::Image { data, .. } => Some(data.as_str()),
            _ => None,
        })
        .collect();
    if supports_images {
        assert_eq!(images, ["page70", "page71", "page72", "page73"]);
    } else {
        assert!(images.is_empty());
    }
    let inspection =
        serde_json::to_value(agent.inspect_context_breakdown(false, true).await).unwrap();
    let categories = inspection["categories"].as_array().unwrap();
    let tokens = |kind| {
        categories
            .iter()
            .find(|category| category["kind"] == kind)
            .unwrap()["tokens"]
            .as_u64()
            .unwrap()
    };
    let estimate = |messages: &[Message]| {
        crate::test_tokens::request_tokens(
            crate::message::TokenFamily::from_model(&agent.provider_model()),
            messages,
        )
        .max(1) as u64
    };
    assert_eq!(tokens("snapcompact"), estimate(&request[..1]));
    assert_eq!(tokens("conversation"), estimate(&request[1..]));
    let saved = super::context_breakdown::inspect_saved(&agent.session, false, true);
    assert_eq!(
        saved.categories.iter().find(|category| category.kind == jcode_session_types::ContextBreakdownKind::Snapcompact).unwrap().tokens,
        None,
    );
    let legacy = agent.inspect_context_breakdown(false, false).await;
    assert!(legacy.categories.iter().all(|category| category.kind != jcode_session_types::ContextBreakdownKind::Snapcompact));
    assert_eq!(
        legacy
            .categories
            .iter()
            .find(
                |category| category.kind == jcode_session_types::ContextBreakdownKind::Conversation
            )
            .unwrap()
            .tokens,
        Some(estimate(&request)),
    );
    assert!(
        request
            .iter()
            .flat_map(|m| m.content.iter())
            .any(|b| matches!(b, ContentBlock::Text { text, .. } if text.contains("old fact")))
    );
}

#[tokio::test]
async fn messages_for_provider_replays_persisted_native_compaction_in_auto_mode() {
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new(provider, registry);

    agent.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "first".to_string(),
            cache_control: None,
        }],
    );
    agent.add_message(
        Role::Assistant,
        vec![ContentBlock::Text {
            text: "second".to_string(),
            cache_control: None,
        }],
    );

    agent
        .apply_openai_native_compaction("enc_auto".to_string(), 1)
        .expect("persist native compaction");

    let (messages, event) = agent.messages_for_provider(None).await.unwrap();
    assert!(event.is_none());
    assert!(!messages.is_empty());
    match &messages[0].content[0] {
        ContentBlock::OpenAICompaction { encrypted_content } => {
            assert_eq!(encrypted_content, "enc_auto");
        }
        other => panic!("expected OpenAI compaction block, got {other:?}"),
    }
    assert!(
        messages
            .iter()
            .any(|message| message.role == Role::Assistant)
    );
}

#[tokio::test]
async fn oversized_openai_native_compaction_is_persisted_as_text_fallback() {
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new(provider, registry);

    agent.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "first".to_string(),
            cache_control: None,
        }],
    );
    agent.add_message(
        Role::Assistant,
        vec![ContentBlock::Text {
            text: "second".to_string(),
            cache_control: None,
        }],
    );

    let oversized =
        "x".repeat(crate::provider::openai_request::OPENAI_ENCRYPTED_CONTENT_SAFE_MAX_CHARS + 1);
    agent
        .apply_openai_native_compaction(oversized, 1)
        .expect("persist fallback compaction");

    let state = agent
        .session
        .compaction()
        .expect("compaction should be persisted");
    assert!(state.openai_encrypted_content.is_none());
    assert!(
        state
            .summary_text
            .contains("OpenAI native compaction state was discarded")
    );

    let (messages, event) = agent.messages_for_provider(None).await.unwrap();
    assert!(event.is_none());
    assert!(!messages.is_empty());
    assert!(messages.iter().all(|message| {
        message
            .content
            .iter()
            .all(|block| !matches!(block, ContentBlock::OpenAICompaction { .. }))
    }));
    match &messages[0].content[0] {
        ContentBlock::Text { text, .. } => {
            assert!(text.contains("Previous Conversation Summary"));
            assert!(text.contains("OpenAI native compaction state was discarded"));
        }
        other => panic!("expected text fallback summary, got {other:?}"),
    }
    assert!(
        messages
            .iter()
            .any(|message| message.role == Role::Assistant)
    );
}

#[tokio::test]
async fn federation_budget_replays_saved_compaction_without_new_inference() {
    let _lock = crate::storage::lock_test_env();
    let (_guard, home) = HomeGuard::new();
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new(provider, registry);
    for (role, text) in [
        (Role::User, "Folded provider input"),
        (Role::Assistant, "Folded answer"),
    ] {
        agent.add_message(
            role,
            vec![ContentBlock::Text {
                text: text.into(),
                cache_control: None,
            }],
        );
    }
    let compacted_count = agent.session.message_count();
    agent.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "Keep this turn".into(),
            cache_control: None,
        }],
    );
    agent
        .session
        .adopt_compaction(Some(crate::session::StoredCompactionState {
            summary_text: "Existing checkpoint summary".into(),
            plan_context: None,
            openai_encrypted_content: None,
            snapcompact: None,
            covers_up_to_turn: 1,
            original_turn_count: 1,
            compacted_count,
        }));
    agent.seed_compaction_from_session();
    crate::server::harness_listener::federation::register_bound_session(
        home.path(),
        agent.session.id(),
    );
    let (request, _) = agent.messages_for_provider(None).await.unwrap();
    let text = request
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("Existing checkpoint summary"), "{text}");
    assert!(text.contains("Keep this turn"), "{text}");
    assert!(!text.contains("Folded answer"), "{text}");
}

#[tokio::test]
async fn federation_budget_refuses_unfunded_manual_compaction() {
    let _lock = crate::storage::lock_test_env();
    let (_guard, home) = HomeGuard::new();
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new(provider, registry);
    for i in 0..30 {
        agent.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: format!("turn {i} {}", "x".repeat(120)),
                cache_control: None,
            }],
        );
    }
    crate::server::harness_listener::federation::register_bound_session(
        home.path(),
        agent.session.id(),
    );
    let (detail, started) = agent.request_manual_compaction();
    assert!(!started, "manual compaction started without request credit");
    assert!(detail.contains("federated budget seat"), "{detail}");
    assert!(!agent.registry.compaction().read().await.is_compacting());
}

#[tokio::test]
async fn messages_for_provider_applies_manual_compaction_in_native_auto_mode() {
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new(provider, registry);

    for i in 0..30 {
        agent.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: format!("turn {i} {}", "x".repeat(120)),
                cache_control: None,
            }],
        );
    }

    agent.provider_session_id = Some("stale-provider-session".to_string());
    let mut route = agent.session.route();
    route.provider_session_id = Some("stale-provider-session".to_string());
    agent.session.apply_route(route);

    let (message, success) = agent.request_manual_compaction();
    assert!(success, "manual compaction should start: {message}");

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut event = None;
    let mut compacted_messages = Vec::new();
    while Instant::now() < deadline {
        let (messages, maybe_event) = agent.messages_for_provider(None).await.unwrap();
        if maybe_event.is_some() {
            event = maybe_event;
            compacted_messages = messages;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let event = event.expect("manual compaction event should be applied");
    assert_eq!(event.trigger, "manual");
    assert!(agent.session.compaction().is_some());
    assert!(agent.provider_session_id.is_none());
    assert!(agent.session.provider_session_id().is_none());
    assert!(agent.session.compaction().as_ref().unwrap().compacted_count > 0);
    let last_user_message = format!("turn 29 {}", "x".repeat(120));
    assert!(
        compacted_messages
            .iter()
            .any(|message| message.content.iter().any(|block| {
                matches!(block, ContentBlock::Text { text, .. } if text == &last_user_message)
            }))
    );
    match &compacted_messages[0].content[0] {
        ContentBlock::Text { text, .. } => {
            assert!(text.contains("Previous Conversation Summary"));
            assert!(text.contains("manual summary from native-auto provider"));
        }
        other => panic!("expected text summary block, got {other:?}"),
    }
}

// ── InterruptSignal tests ────────────────────────────────────────────────

/// A session carrying every conversation class reports one sub-row per class,
/// attributes tool results to their tool, and keeps the Conversation category
/// equal to the sum of its parts.
#[tokio::test]
async fn conversation_breakdown_splits_each_block_class_and_sums_to_the_total() {
    use jcode_message_types::ConversationPart;
    use jcode_session_types::ContextBreakdownKind;

    let provider: Arc<dyn Provider> = Arc::new(ArchiveReplayProvider { images: true });
    let mut agent = Agent::new(provider, Registry::empty());
    agent.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "please check the build".into(),
            cache_control: None,
        }],
    );
    agent.add_message_with_display_role(
        Role::User,
        vec![ContentBlock::Text {
            text: "<system-reminder>\n<todo>one</todo>\n</system-reminder>".into(),
            cache_control: None,
        }],
        Some(crate::session::StoredDisplayRole::System),
    );
    agent.add_message(
        Role::Assistant,
        vec![
            ContentBlock::AnthropicThinking {
                thinking: "The build log points at a missing field.".into(),
                signature: "sig".into(),
            },
            ContentBlock::Text {
                text: "Running the check".into(),
                cache_control: None,
            },
            ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "bash".into(),
                input: serde_json::json!({"command": "cargo check"}),
                thought_signature: None,
            },
        ],
    );
    agent.add_message(
        Role::User,
        vec![
            ContentBlock::ToolResult {
                tool_use_id: "call_1".into(),
                content: "Finished dev profile in 3.2s".into(),
                is_error: None,
            },
            ContentBlock::Image {
                media_type: "image/png".into(),
                data: "aGVsbG8=".into(),
            },
        ],
    );
    agent.add_message(
        Role::Assistant,
        vec![ContentBlock::ProviderNative {
            provider: "openai".into(),
            item: serde_json::json!({
                "type": "web_search_call",
                "id": "ws_1",
                "status": "completed",
            }),
        }],
    );

    let breakdown = agent.inspect_context_breakdown(false, true).await;
    let conversation = breakdown
        .conversation
        .as_ref()
        .expect("conversation sub-rows");
    let part = |kind: ConversationPart| {
        conversation
            .parts
            .iter()
            .find(|part| part.kind == kind)
            .unwrap_or_else(|| panic!("missing {kind:?}"))
            .tokens
    };
    for kind in ConversationPart::ALL {
        assert!(part(kind) > 0, "{kind:?} must be reported");
    }
    let sum: u64 = conversation.parts.iter().map(|part| part.tokens).sum();
    assert_eq!(conversation.total_tokens, Some(sum));
    let category = breakdown
        .categories
        .iter()
        .find(|category| category.kind == ContextBreakdownKind::Conversation)
        .and_then(|category| category.tokens)
        .expect("conversation category");
    assert_eq!(category, sum, "the category mirrors the sub-rows");
    let tool_results = conversation
        .parts
        .iter()
        .find(|part| part.kind == ConversationPart::ToolResults)
        .expect("tool results");
    assert_eq!(
        tool_results.tools.first().map(|tool| tool.name.as_str()),
        Some("bash")
    );
    assert!(tool_results.tools[0].tokens > 0);
}

/// A repeated guidance paragraph is stored as a pointer. When compaction
/// folds the only full copy, the request carries the paragraph again.
#[tokio::test]
async fn deduplicated_tool_guidance_survives_compaction_of_its_first_copy() {
    let _lock = crate::storage::lock_test_env();
    let provider: Arc<dyn Provider> = Arc::new(ArchiveReplayProvider { images: false });
    let mut agent = Agent::new(provider, Registry::empty());
    let guidance = crate::tool::BACKGROUND_WAIT_GUIDANCE;
    for task in 1..=3 {
        let id = format!("call_bg_{task}");
        agent.add_message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: id.clone(),
                name: "bash".into(),
                input: serde_json::json!({"command": "sleep 1", "run_in_background": true}),
                thought_signature: None,
            }],
        );
        let mut output = crate::tool::ToolOutput::new(format!(
            "Command started in background (task_id: {task}).\n\n{guidance}"
        ))
        .with_metadata(serde_json::json!({"background": true}));
        agent.dedup_tool_status_guidance("bash", &mut output);
        assert_eq!(
            output.output.contains(guidance),
            task == 1,
            "{}",
            output.output
        );
        agent.add_tool_result(
            vec![ContentBlock::ToolResult {
                tool_use_id: id,
                content: output.output,
                is_error: None,
            }],
            10,
            None,
            None,
            None,
        );
    }
    agent.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "continue".into(),
            cache_control: None,
        }],
    );
    let results = |messages: &[Message]| -> Vec<String> {
        messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect()
    };

    let before = results(agent.session.provider_messages());
    assert_eq!(before.len(), 3);
    assert_eq!(before.iter().filter(|r| r.contains(guidance)).count(), 1);

    // Fold the first call and its result, the only full copy.
    let fold = agent
        .session
        .provider_messages()
        .iter()
        .position(|message| {
            message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolUse { id, .. } if id == "call_bg_2"))
        })
        .unwrap();
    agent
        .session
        .adopt_compaction(Some(crate::session::StoredCompactionState {
            summary_text: "Earlier work summary".into(),
            plan_context: None,
            openai_encrypted_content: None,
            snapcompact: None,
            covers_up_to_turn: 0,
            original_turn_count: 0,
            compacted_count: fold,
        }));
    agent.seed_compaction_from_session();
    let (after, _) = agent.messages_for_provider(None).await.unwrap();
    let after = results(&after);
    assert_eq!(after.len(), 2, "{after:#?}");
    assert!(after[0].starts_with("Command started in background (task_id: 2)."));
    assert!(after[0].ends_with(guidance), "{}", after[0]);
    assert!(!after[1].contains(guidance), "{}", after[1]);
    // The stored history keeps the pointer; only the request changes.
    assert!(
        agent
            .session
            .provider_messages()
            .iter()
            .flat_map(|message| message.content.iter())
            .filter(|block| matches!(block, ContentBlock::ToolResult { content, .. } if content.contains(guidance)))
            .count()
            == 1
    );
}
