use super::*;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dialect {
    Anthropic,
    Fable,
    Responses,
}

#[async_trait]
impl Provider for Dialect {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        Ok(Box::pin(futures::stream::iter([
            Ok(StreamEvent::TextDelta(
                "Summary of the folded history.".into(),
            )),
            Ok(StreamEvent::MessageEnd { stop_reason: None }),
        ])))
    }

    fn name(&self) -> &str {
        match self {
            Self::Anthropic | Self::Fable => "Anthropic",
            Self::Responses => "OpenAI",
        }
    }

    fn model(&self) -> String {
        match self {
            Self::Anthropic => "claude-opus-5-5",
            Self::Fable => "claude-fable-5-2",
            Self::Responses => "gpt-5.4",
        }
        .into()
    }

    fn supports_compaction(&self) -> bool {
        true
    }
    fn supports_deferred_tools(&self) -> bool {
        true
    }
    fn supports_image_input(&self) -> bool {
        true
    }
    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(*self)
    }
}

async fn request(agent: &mut Agent, dialect: Dialect) -> Value {
    let tools = agent.tool_definitions().await;
    agent.freeze_static_prompt();
    agent.record_prompt_inputs().unwrap();
    let prompt = agent.build_system_prompt_split(None);
    let (history, _) = agent.messages_for_provider(None).await.unwrap();
    let tools = agent.prepare_tools_for_request(tools, &history).unwrap();
    let messages = Message::with_timestamps(&history);
    wire_request(
        dialect,
        &messages,
        &tools,
        &prompt.static_part,
        &prompt.dynamic_part,
    )
}

fn wire_request(
    dialect: Dialect,
    messages: &[Message],
    tools: &[ToolDefinition],
    system: &str,
    dynamic: &str,
) -> Value {
    match dialect {
        Dialect::Anthropic | Dialect::Fable => {
            use jcode_provider_anthropic as wire;
            let tools = wire::format_tools(tools, false, true);
            let mut items = serde_json::to_value(wire::format_messages_for_request(
                messages, false, &tools, true, dynamic, true,
            ))
            .unwrap();
            // Breakpoints deliberately move as stable history grows. Compare
            // the prompt bytes, not the placement of these transport controls.
            for item in items.as_array_mut().unwrap() {
                for block in item["content"].as_array_mut().unwrap() {
                    block.as_object_mut().unwrap().remove("cache_control");
                }
            }
            json!({"system": wire::build_system_param(system, false, true), "tools": tools, "items": items})
        }
        Dialect::Responses => {
            use crate::provider::openai_request as wire;
            let mut items = wire::build_responses_input(messages);
            wire::insert_additional_tools(&mut items, messages, tools);
            json!({"system": system, "tools": wire::build_tools(tools), "items": items})
        }
    }
}

#[path = "restart_cache_finish_tests.rs"]
mod finish_tests;

#[path = "restart_cache_user_response_tests.rs"]
mod user_response_tests;

fn append_text(agent: &mut Agent, role: Role, text: &str) {
    agent.add_message(role, Message::user(text).content.to_vec());
}

#[tokio::test]
async fn fable_compacted_plan_stays_at_its_first_wire_position_after_wakes() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let dialect = Dialect::Fable;
    let mut agent = Agent::new(Arc::new(dialect), Registry::empty());
    let cutoff = agent.session.message_count();
    agent
        .session
        .adopt_compaction(Some(crate::session::StoredCompactionState {
            summary_text: "Earlier fixture context".into(),
            plan_context: Some(String::new()),
            openai_encrypted_content: None,
            snapcompact: None,
            covers_up_to_turn: cutoff,
            original_turn_count: cutoff,
            compacted_count: cutoff,
        }));
    agent.seed_compaction_from_session();
    let mut todo = crate::todo::TodoItem {
        id: "check".into(),
        content: "Check the fixture record".into(),
        status: "in_progress".into(),
        ..Default::default()
    };
    crate::todo::save_todos(agent.session_id(), std::slice::from_ref(&todo)).unwrap();

    for (wake, next) in [
        (
            "🐝 **Swarm await finished**\n\nFixture result",
            "Worker budget notice",
        ),
        (
            "🐝 **Swarm await finished**\n\nSecond fixture result",
            "Another worker notice",
        ),
    ] {
        append_text(&mut agent, Role::User, wake);
        let first = request(&mut agent, dialect).await;
        assert!(
            first["items"]
                .to_string()
                .contains("Check the fixture record")
        );
        if todo.status == "completed" {
            assert!(
                first["items"]
                    .to_string()
                    .contains("1 completed (not listed)")
            );
        }
        agent.add_message(
            Role::Assistant,
            vec![
                ContentBlock::AnthropicThinking {
                    thinking: "Consider the fixture.".into(),
                    signature: "synthetic-signature".into(),
                },
                ContentBlock::Text {
                    text: "I will continue the fixture task.".into(),
                    cache_control: None,
                },
            ],
        );
        append_text(&mut agent, Role::User, next);
        let second = request(&mut agent, dialect).await;
        let prefix = first["items"].as_array().unwrap();
        let next_items = second["items"].as_array().unwrap();
        let common = prefix
            .iter()
            .zip(next_items)
            .take_while(|(a, b)| a == b)
            .count();
        assert_eq!(
            common,
            prefix.len(),
            "Fable rewrote an earlier wire message after a wake"
        );
        assert_eq!(
            next_items[prefix.len()]["content"][0]["signature"],
            "synthetic-signature"
        );
        assert!(
            !next_items
                .last()
                .unwrap()
                .to_string()
                .contains("## Current todo plan")
        );

        append_text(
            &mut agent,
            Role::Assistant,
            "The fixture task is still running.",
        );
        todo.status = "completed".into();
        crate::todo::save_todos(agent.session_id(), std::slice::from_ref(&todo)).unwrap();
    }
}

#[tokio::test]
async fn same_directory_restore_does_not_replace_the_initial_prompt_prefix() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let project = tempfile::tempdir().unwrap();
    let directory = project.path().to_str().unwrap();
    let original = format!(
        "<system-reminder>\n# Session Context\nDate: 2001-02-03\nTime: 04:05:06\nWorking directory: {directory}\n</system-reminder>"
    );
    let provider = Arc::new(Dialect::Anthropic);
    let mut before =
        Agent::new_with_initial_working_dir(provider.clone(), Registry::empty(), Some(directory));
    assert!(before.session.has_session_context_message());
    let mut fixture = crate::session::Session::create(None, None);
    fixture.apply_workspace(crate::session::Workspace {
        working_dir: Some(directory.to_string()),
        ..fixture.workspace()
    });
    fixture.add_message_with_display_role(
        Role::User,
        Message::user(&original).content.to_vec(),
        Some(crate::session::StoredDisplayRole::System),
    );
    fixture.save_prepared().unwrap();
    before.restore_session(fixture.id()).unwrap();
    let cached = request(&mut before, Dialect::Anthropic).await;
    assert_eq!(cached["items"][0]["content"][0]["text"], original);

    let mut after =
        Agent::new_with_initial_working_dir(provider, Registry::empty(), Some(directory));
    after
        .restore_session_with_working_dir(fixture.id(), Some(directory))
        .unwrap();
    assert_eq!(request(&mut after, Dialect::Anthropic).await, cached);
}

async fn registry(deferred_online: bool) -> Registry {
    let registry = Registry::empty();
    for name in ["read", "mcp__fixture__inspect"]
        .into_iter()
        .take(if deferred_online { 2 } else { 1 })
    {
        registry
            .register(name.into(), Arc::new(FakeMcpTool { name: name.into() }))
            .await;
    }
    registry
}

async fn restore_wire(dialect: Dialect, case: &str) {
    let _guard = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = super::cold_cache::TestHome(jcode_env::var_os("JCODE_HOME"), home);
    crate::env::set_var("JCODE_HOME", _home.1.path());
    crate::config::Config::invalidate_cache();
    let project = _home.1.path();
    let agents_md = project.join("AGENTS.md");
    std::fs::write(&agents_md, "Before restart.\n").unwrap();
    let deferred = case == "deferred";
    let mut agent = Agent::new_with_initial_working_dir(
        Arc::new(dialect),
        registry(deferred).await,
        project.to_str(),
    );
    agent.session.ensure_initial_session_context_message();
    append_text(&mut agent, Role::User, "Retain this exact user text.");
    append_text(&mut agent, Role::Assistant, "Archived answer.");
    let cutoff = agent.session.message_count();
    append_text(&mut agent, Role::User, "Still active.");
    if deferred {
        agent.add_message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "call_fixture".into(),
                name: "read".into(),
                input: json!({}),
                thought_signature: None,
            }],
        );
        let mut blocks = vec![
            ContentBlock::ToolResult {
                tool_use_id: "call_fixture".into(),
                content: "Found a tool.".into(),
                is_error: None,
            },
            ContentBlock::ToolReference {
                tool_use_id: "call_fixture".into(),
                tool_name: "mcp__fixture__inspect".into(),
            },
        ];
        if dialect == Dialect::Responses {
            crate::provider::openai_request::freeze_deferred_tools(
                &mut blocks,
                &agent.tool_definitions().await,
            );
        }
        agent.add_message(Role::User, blocks);
    }
    let has_checkpoint = matches!(case, "summary" | "legacy_plan" | "snapcompact" | "native");
    if has_checkpoint {
        agent
            .session
            .adopt_compaction(Some(crate::session::StoredCompactionState {
                summary_text: "Saved summary.".into(),
                plan_context: Some(if case == "legacy_plan" {
                    "[>] Retain the plan".into()
                } else {
                    "<system-reminder>\n[>] Retain the plan\n</system-reminder>".into()
                }),
                openai_encrypted_content: (case == "native").then(|| "opaque-compaction".into()),
                snapcompact: (case == "snapcompact").then(|| {
                    jcode_message_types::SnapcompactArchive {
                        source: "Retain this exact user text.".into(),
                        pages: vec!["cG5n".into()],
                        index: String::new(),
                        decisions: "Active decision.".into(),
                        deferred_decisions: "Late decision for the next checkpoint.".into(),
                        page_ranges: vec![],
                        render_key: String::new(),
                    }
                }),
                covers_up_to_turn: cutoff,
                original_turn_count: cutoff,
                compacted_count: cutoff,
            }));
        agent.seed_compaction_from_session();
    }
    let before = request(&mut agent, dialect).await;
    if case == "snapcompact" {
        assert!(before.to_string().contains("Active decision."));
        assert!(!before.to_string().contains("Late decision"));
        assert!(before.to_string().contains("cG5n"));
    }
    if case == "native" {
        assert!(before.to_string().contains("opaque-compaction"));
    }
    if deferred {
        assert!(
            before["items"]
                .to_string()
                .contains("mcp__fixture__inspect")
        );
    }
    append_text(
        &mut agent,
        Role::Assistant,
        "Reply to the request before restart.",
    );
    agent.session.save().unwrap();
    let id = agent.session_id().to_owned();
    drop(agent);
    std::fs::write(&agents_md, "Different rule after restart.\n").unwrap();
    let mut restored = Agent::new(
        Arc::new(dialect),
        if case == "plain" {
            assert!(before["tools"].to_string().contains("read"));
            Registry::empty()
        } else {
            registry(false).await
        },
    );
    restored.restore_session(&id).unwrap();
    append_text(&mut restored, Role::User, "New request after restart.");
    let after = request(&mut restored, dialect).await;
    if has_checkpoint {
        for wire in [&before, &after] {
            assert_eq!(
                wire["items"]
                    .to_string()
                    .matches("[>] Retain the plan")
                    .count(),
                1,
                "{case}: checkpoint plan must occur exactly once"
            );
        }
    }
    assert_eq!(before["system"], after["system"], "{case}: static system");
    let a = before["items"].as_array().unwrap();
    let b = after["items"].as_array().unwrap();
    assert!(
        b.len() > a.len(),
        "{case}: restored request has no new items"
    );
    for (i, (a, b)) in a.iter().zip(b).enumerate() {
        assert!(
            serde_json::to_vec(a).unwrap() == serde_json::to_vec(b).unwrap(),
            "{case}: item {i}: {a} != {b}"
        );
    }
    assert_eq!(before["tools"], after["tools"], "{case}: tools");
}

#[tokio::test]
async fn restart_cache_anthropic() {
    for case in ["plain", "summary", "snapcompact"] {
        restore_wire(Dialect::Anthropic, case).await;
    }
}

#[tokio::test]
async fn desktop_attach_after_restart_preserves_provider_tool_hash() {
    let _guard = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = super::cold_cache::TestHome(jcode_env::var_os("JCODE_HOME"), home);
    crate::env::set_var("JCODE_HOME", _home.1.path());
    crate::config::Config::invalidate_cache();

    let dialect = Dialect::Anthropic;
    let mut agent = Agent::new_with_initial_working_dir(
        Arc::new(dialect),
        Registry::new(Arc::new(dialect)).await,
        _home.1.path().to_str(),
    );
    // The applet tool is only advertised while the `native-ui` mode is pinned.
    agent.mode_command("native-ui").unwrap();
    append_text(&mut agent, Role::User, "Before reload.");
    let before = request(&mut agent, dialect).await;
    append_text(&mut agent, Role::Assistant, "Reply before reload.");
    agent.session.save().unwrap();
    let id = agent.session_id().to_owned();
    drop(agent);

    let mut restored = Agent::new_with_session(
        Arc::new(dialect),
        Registry::new(Arc::new(dialect)).await,
        Session::load(&id).unwrap(),
        None,
    );
    append_text(&mut restored, Role::User, "Before Desktop attaches.");
    let after_reload = request(&mut restored, dialect).await;
    let tool_hash =
        |wire: &Value| crate::agent::cache_request::stable_hash_str(&wire["tools"].to_string());
    assert_eq!(tool_hash(&before), tool_hash(&after_reload), "after reload");

    let names = before["tools"].as_array().unwrap();
    assert!(names.iter().any(|d| d["name"] == "applet"));
    assert!(!names.iter().any(|d| d["name"] == "user_response"));
    for _ in 0..2 {
        let desktop = crate::tool::interactive::attach_desktop(&id);
        assert_eq!(
            tool_hash(&before),
            tool_hash(&request(&mut restored, dialect).await),
            "after attach"
        );
        drop(desktop);
        assert_eq!(
            tool_hash(&before),
            tool_hash(&request(&mut restored, dialect).await),
            "after detach"
        );
    }

    let mut desktop_first = Agent::new_with_initial_working_dir(
        Arc::new(dialect),
        Registry::new(Arc::new(dialect)).await,
        _home.1.path().to_str(),
    );
    let desktop = crate::tool::interactive::attach_desktop(desktop_first.session_id());
    append_text(&mut desktop_first, Role::User, "With Desktop attached.");
    let attached = request(&mut desktop_first, dialect).await;
    // The fork retired `user_response`: a new session never offers it, even
    // to an opted-in Desktop.
    assert!(!has_user_response(&attached));
    drop(desktop);
    assert_eq!(
        tool_hash(&attached),
        tool_hash(&request(&mut desktop_first, dialect).await)
    );
}

fn has_user_response(wire: &Value) -> bool {
    wire["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["name"] == "user_response")
}

fn set_user_response_setting(home: &std::path::Path, enabled: bool) {
    std::fs::write(
        home.join("config.toml"),
        format!("[tools]\nuser_response = {enabled}\n"),
    )
    .unwrap();
    crate::config::Config::invalidate_cache();
}

/// `[tools] user_response` decides at session start and at the next cold
/// unlock. Flipping it never rewrites a live session's frozen tool list.
#[tokio::test]
async fn user_response_setting_applies_at_session_start_and_cold_unlock() {
    let _guard = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = super::cold_cache::TestHome(jcode_env::var_os("JCODE_HOME"), home);
    crate::env::set_var("JCODE_HOME", _home.1.path());
    let dialect = Dialect::Anthropic;

    for enabled in [true, false] {
        set_user_response_setting(_home.1.path(), enabled);
        let mut agent = Agent::new_with_initial_working_dir(
            Arc::new(dialect),
            Registry::new(Arc::new(dialect)).await,
            _home.1.path().to_str(),
        );
        let _desktop = crate::tool::interactive::attach_desktop(agent.session_id());
        append_text(&mut agent, Role::User, "First turn.");
        let first = request(&mut agent, dialect).await;
        assert_eq!(has_user_response(&first), enabled, "session start");

        // A flip mid-session waits for a cold unlock, even across a rebuild.
        set_user_response_setting(_home.1.path(), !enabled);
        agent.unlock_tools();
        append_text(&mut agent, Role::Assistant, "Reply.");
        append_text(&mut agent, Role::User, "After an MCP reload.");
        let rebuilt = request(&mut agent, dialect).await;
        assert_eq!(first["tools"], rebuilt["tools"], "warm rebuild");

        agent.note_compaction_applied();
        append_text(&mut agent, Role::User, "After compaction.");
        let cold = request(&mut agent, dialect).await;
        assert_eq!(has_user_response(&cold), !enabled, "cold unlock");
    }
}

/// A session the previous daemon already sent `user_response` to keeps it
/// across the reload, so its cached prefix survives the rollout. It drops the
/// tool at the next compaction, where the prefix is rewritten anyway.
#[tokio::test]
async fn legacy_user_response_survives_restart_until_compaction() {
    let _guard = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = super::cold_cache::TestHome(jcode_env::var_os("JCODE_HOME"), home);
    crate::env::set_var("JCODE_HOME", _home.1.path());
    std::fs::write(
        _home.1.path().join("config.toml"),
        "[compaction]\nsnapcompact = false\n",
    )
    .unwrap();
    crate::config::Config::invalidate_cache();

    let dialect = Dialect::Anthropic;
    let registry = Registry::new(Arc::new(dialect)).await;
    let user_response = registry
        .definitions(None)
        .await
        .into_iter()
        .find(|def| def.name == "user_response")
        .expect("the built-in tool stays registered");
    let mut agent =
        Agent::new_with_initial_working_dir(Arc::new(dialect), registry, _home.1.path().to_str());
    for _ in 0..8 {
        append_text(&mut agent, Role::User, &"Build this feature. ".repeat(500));
        append_text(&mut agent, Role::Assistant, "Done.");
    }
    request(&mut agent, dialect).await;
    agent.session.save().unwrap();
    let id = agent.session_id().to_owned();
    drop(agent);

    // What the previous daemon sent: the same surface with `user_response`.
    let sidecar = crate::session::session_path(&id)
        .unwrap()
        .with_extension("tool-surface");
    let mut surface: Value = serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
    // Eager definitions lead; deferred ones follow, as the lock replays them.
    let tools = surface["tools"].as_array_mut().unwrap();
    let eager_end = tools
        .iter()
        .position(|def| def["defer_loading"] == true)
        .unwrap_or(tools.len());
    tools.insert(eager_end, serde_json::to_value(&user_response).unwrap());
    crate::storage::write_json_secret_sidecar(&sidecar, &surface).unwrap();
    let sent: Vec<ToolDefinition> = serde_json::from_value(surface["tools"].clone()).unwrap();
    let before = wire_request(dialect, &[], &sent, "", "");

    let mut restored = Agent::new_with_session(
        Arc::new(dialect),
        Registry::new(Arc::new(dialect)).await,
        Session::load(&id).unwrap(),
        None,
    );
    let _desktop = crate::tool::interactive::attach_desktop(&id);
    append_text(&mut restored, Role::User, "After reload.");
    let after = request(&mut restored, dialect).await;
    assert!(has_user_response(&after), "legacy session keeps the tool");
    assert_eq!(
        before["tools"].to_string(),
        after["tools"].to_string(),
        "tool definitions must be byte-identical across the reload"
    );

    // A rebuild that is not a compaction (MCP reload) keeps the tool.
    restored.unlock_tools();
    append_text(&mut restored, Role::Assistant, "Reply.");
    append_text(&mut restored, Role::User, "After an MCP reload.");
    assert!(has_user_response(&request(&mut restored, dialect).await));

    append_text(
        &mut restored,
        Role::Assistant,
        "Last reply before compaction.",
    );
    restored.session.save().unwrap();
    restored
        .registry
        .compaction()
        .write()
        .await
        .update_observed_input_tokens(190_000);
    let (detail, started) = restored.request_manual_compaction();
    assert!(started, "{detail}");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (event, error, pending) = restored.poll_compaction_status();
            if event.is_some() {
                break;
            }
            assert!(pending, "{error:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    append_text(&mut restored, Role::User, "After compaction.");
    let compacted = request(&mut restored, dialect).await;
    assert!(
        !has_user_response(&compacted),
        "compaction retires the tool"
    );

    // Once retired, a later reload does not bring it back.
    restored.session.save().unwrap();
    drop(restored);
    let mut reloaded = Agent::new_with_session(
        Arc::new(dialect),
        Registry::new(Arc::new(dialect)).await,
        Session::load(&id).unwrap(),
        None,
    );
    reloaded.unlock_tools();
    append_text(&mut reloaded, Role::User, "After the second reload.");
    assert!(!has_user_response(&request(&mut reloaded, dialect).await));
}

#[tokio::test]
async fn restart_cache_responses() {
    for case in ["plain", "summary", "snapcompact", "native"] {
        restore_wire(Dialect::Responses, case).await;
    }
}

#[tokio::test]
async fn restart_cache_legacy_plan_anthropic() {
    restore_wire(Dialect::Anthropic, "legacy_plan").await;
}

#[tokio::test]
async fn restart_cache_legacy_plan_responses() {
    restore_wire(Dialect::Responses, "legacy_plan").await;
}

#[tokio::test]
async fn restart_cache_deferred_anthropic() {
    restore_wire(Dialect::Anthropic, "deferred").await;
}

#[tokio::test]
async fn restart_cache_deferred_responses() {
    restore_wire(Dialect::Responses, "deferred").await;
}

#[test]
fn restart_cache_continue_is_outside_anthropic_cached_history() {
    use jcode_provider_anthropic as wire;

    let history = [
        Message::user("First request"),
        Message::assistant_text("Reply"),
    ];
    let mut with_nudge = history.to_vec();
    with_nudge.push(
        super::super::messages::trailing_assistant_nudge(&history)
            .unwrap()
            .into_request_only(),
    );
    let (base, base_boundary) =
        wire::format_messages_for_request_with_boundary(&history, false, &[], true, "", true);
    let (with_nudge, boundary) =
        wire::format_messages_for_request_with_boundary(&with_nudge, false, &[], true, "", true);
    assert_eq!(boundary, base_boundary);
    let base = serde_json::to_value(base).unwrap();
    let with_nudge = serde_json::to_value(with_nudge).unwrap();
    let items = with_nudge.as_array().unwrap();
    assert_eq!(base.as_array().unwrap(), &items[..boundary.0]);
    let nudge = &items[boundary.0]["content"][0];
    assert_eq!(nudge["text"], "Continue.");
    assert!(nudge.get("cache_control").is_none());
}

#[tokio::test]
async fn restart_cache_monitor_attributes_idle_manual_compaction() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let home = crate::storage::jcode_dir().unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[compaction]\nsnapcompact = false\n",
    )
    .unwrap();
    crate::config::Config::invalidate_cache();
    let dialect = Dialect::Anthropic;
    let mut agent =
        Agent::new_with_initial_working_dir(Arc::new(dialect), Registry::empty(), home.to_str());
    let model = dialect.model();
    let event = super::super::cache_request::kv_cache_request_event(&[], &[], "", &[]);
    let canonical = |wire: &Value| {
        use jcode_provider_core::fingerprint::{CanonicalInput, stable_hash_json};
        CanonicalInput {
            provider: "anthropic".into(),
            format: "anthropic_messages_split".into(),
            model: model.clone(),
            item_hashes: wire["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(stable_hash_json)
                .collect(),
            system_hash: Some(stable_hash_json(&wire["system"])),
            tools_hash: Some(stable_hash_json(&wire["tools"])),
            request_options_hash: None,
            responses_request_only_suffix: None,
        }
    };
    for _ in 0..8 {
        append_text(&mut agent, Role::User, &"Build this feature. ".repeat(500));
        append_text(&mut agent, Role::Assistant, "Done.");
    }
    append_text(&mut agent, Role::User, "Before compaction");
    let before = canonical(&request(&mut agent, dialect).await);
    agent.begin_kv_cache_monitor_request(&event, &model);
    agent.kv_cache_monitor.note_canonical_input(before.clone());
    assert!(
        agent
            .finish_kv_cache_monitor_request(0, Some(10_000), Some(10_000))
            .is_none()
    );
    append_text(&mut agent, Role::Assistant, "Last reply before compaction");
    agent.session.save().unwrap();

    agent
        .registry
        .compaction()
        .write()
        .await
        .update_observed_input_tokens(190_000);
    let (detail, started) = agent.request_manual_compaction();
    assert!(started, "{detail}");
    let applied = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (event, error, pending) = agent.poll_compaction_status();
            if let Some(event) = event {
                break event;
            }
            assert!(pending, "{error:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(applied.trigger, "manual");
    let id = agent.session_id().to_owned();
    drop(agent);

    let mut restored = Agent::new(Arc::new(dialect), Registry::empty());
    restored.restore_session(&id).unwrap();
    append_text(&mut restored, Role::User, "After restart");
    let after = canonical(&request(&mut restored, dialect).await);
    assert_eq!(before.system_hash, after.system_hash);
    assert_eq!(before.tools_hash, after.tools_hash);
    assert!(!after.item_hashes.starts_with(&before.item_hashes));
    restored.begin_kv_cache_monitor_request(&event, &model);
    restored
        .kv_cache_monitor
        .note_canonical_input(after.clone());
    let miss = restored.finish_kv_cache_monitor_request(0, Some(1_000), Some(19_000));
    assert!(
        matches!(&miss, Some(ServerEvent::KvCacheMiss { reason, harness_caused: false, documented_cause, message, .. })
            if reason == "compaction" && documented_cause.as_deref() == Some("session_compaction")
                && message.starts_with("KV cache refresh [session_compaction]")),
        "{miss:?}"
    );

    drop(restored);
    let mut restored = Agent::new(Arc::new(dialect), Registry::empty());
    restored.restore_session(&id).unwrap();
    restored.begin_kv_cache_monitor_request(&event, &model);
    let mut unexpected = after;
    unexpected.item_hashes[0] ^= 1;
    restored.kv_cache_monitor.note_canonical_input(unexpected);
    let miss = restored.finish_kv_cache_monitor_request(0, Some(1_000), Some(19_000));
    assert!(
        matches!(&miss, Some(ServerEvent::KvCacheMiss { reason, harness_caused: true, .. }) if reason == "prefix_changed"),
        "{miss:?}"
    );
}

/// A session compacted in this process, with the next two requests built the
/// way the daemon builds them: the first rewrites the cache by design, the
/// second must read it back.
#[tokio::test]
async fn compaction_in_process_makes_one_expected_rewrite_then_a_stable_prefix() {
    use jcode_provider_core::fingerprint::{CanonicalInput, stable_hash_json};
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let home = crate::storage::jcode_dir().unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[compaction]\nsnapcompact = false\n",
    )
    .unwrap();
    crate::config::Config::invalidate_cache();
    let dialect = Dialect::Anthropic;
    let mut agent =
        Agent::new_with_initial_working_dir(Arc::new(dialect), Registry::empty(), home.to_str());
    let model = dialect.model();
    let event = super::super::cache_request::kv_cache_request_event(&[], &[], "", &[]);
    let canonical = |wire: &Value| CanonicalInput {
        provider: "anthropic".into(),
        format: "anthropic_messages_split".into(),
        model: model.clone(),
        item_hashes: wire["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(stable_hash_json)
            .collect(),
        system_hash: Some(stable_hash_json(&wire["system"])),
        tools_hash: Some(stable_hash_json(&wire["tools"])),
        request_options_hash: None,
        responses_request_only_suffix: None,
    };
    for _ in 0..8 {
        append_text(&mut agent, Role::User, &"Build this feature. ".repeat(500));
        append_text(&mut agent, Role::Assistant, "Done.");
    }
    append_text(&mut agent, Role::User, "Before compaction");
    let before = canonical(&request(&mut agent, dialect).await);
    agent.begin_kv_cache_monitor_request(&event, &model);
    agent.kv_cache_monitor.note_canonical_input(before);
    assert!(
        agent
            .finish_kv_cache_monitor_request(0, Some(150_000), Some(1_000))
            .is_none()
    );
    append_text(&mut agent, Role::Assistant, "Last reply before compaction");
    agent.session.save().unwrap();
    agent
        .registry
        .compaction()
        .write()
        .await
        .update_observed_input_tokens(190_000);
    let (detail, started) = agent.request_manual_compaction();
    assert!(started, "{detail}");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (event, error, pending) = agent.poll_compaction_status();
            if event.is_some() {
                break;
            }
            assert!(pending, "{error:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // First request after the compaction: everything is written, nothing read.
    append_text(&mut agent, Role::User, "After compaction");
    let first = canonical(&request(&mut agent, dialect).await);
    agent.begin_kv_cache_monitor_request(&event, &model);
    agent.kv_cache_monitor.note_canonical_input(first.clone());
    let miss = agent.finish_kv_cache_monitor_request(4, Some(0), Some(130_000));
    assert!(
        matches!(&miss, Some(ServerEvent::KvCacheMiss { reason, harness_caused: false, documented_cause, message, .. })
            if reason == "compaction" && documented_cause.as_deref() == Some("session_compaction")
                && message.starts_with("KV cache refresh [session_compaction]")),
        "{miss:?}"
    );

    // From the second request on, the prefix is stable and the cache is read.
    append_text(&mut agent, Role::Assistant, "Working on it.");
    append_text(&mut agent, Role::User, "Continue");
    let second = canonical(&request(&mut agent, dialect).await);
    assert_eq!(first.system_hash, second.system_hash);
    assert_eq!(first.tools_hash, second.tools_hash);
    assert!(
        second.item_hashes.starts_with(&first.item_hashes),
        "the second post-compaction request must extend the first one's prefix"
    );
    agent.begin_kv_cache_monitor_request(&event, &model);
    agent.kv_cache_monitor.note_canonical_input(second);
    let miss = agent.finish_kv_cache_monitor_request(300, Some(129_000), Some(1_200));
    assert!(miss.is_none(), "no second miss after the rewrite: {miss:?}");
}

#[tokio::test]
async fn restart_cache_monitor_reports_first_changed_canonical_item() {
    let _guard = crate::storage::lock_test_env();
    let home = super::cold_cache::TestHome(
        jcode_env::var_os("JCODE_HOME"),
        tempfile::tempdir().unwrap(),
    );
    crate::env::set_var("JCODE_HOME", home.1.path());
    crate::config::Config::invalidate_cache();
    let event = super::super::cache_request::kv_cache_request_event(
        &[Message::user("same local input")],
        &[],
        "instructions",
        &[],
    );
    let canonical = |hash| jcode_provider_core::fingerprint::CanonicalInput {
        provider: "anthropic".into(),
        format: "anthropic_messages_split".into(),
        model: "claude-opus-5-5".into(),
        item_hashes: vec![10, hash],
        system_hash: Some(100),
        tools_hash: Some(200),
        request_options_hash: None,
        responses_request_only_suffix: None,
    };
    let mut agent = Agent::new(Arc::new(Dialect::Anthropic), Registry::empty());
    append_text(&mut agent, Role::User, "Existing request");
    agent.begin_kv_cache_monitor_request(&event, "claude-opus-5-5");
    agent.kv_cache_monitor.note_canonical_input(canonical(20));
    assert!(
        agent
            .finish_kv_cache_monitor_request(0, Some(10_000), Some(10_000))
            .is_none()
    );
    let method = crate::session::CACHE_COLD_DIVIDER_METHOD;
    agent.session.record_compaction_event(
        &crate::compaction::CompactionEvent {
            trigger: "cache_expiry".into(),
            method: Some(method.into()),
            pre_tokens: Some(20_000),
            post_tokens: Some(20_000),
            tokens_saved: Some(0),
            duration_ms: None,
            messages_dropped: None,
            messages_compacted: None,
            summary_chars: None,
            active_messages: None,
        },
        Some(method),
        None,
    );
    agent.session.save().unwrap();
    let id = agent.session.id().to_owned();
    drop(agent);

    let mut restored = Agent::new(Arc::new(Dialect::Anthropic), Registry::empty());
    restored.restore_session(&id).unwrap();
    restored.begin_kv_cache_monitor_request(&event, "claude-opus-5-5");
    restored
        .kv_cache_monitor
        .note_canonical_input(canonical(21));
    let miss = restored.finish_kv_cache_monitor_request(0, Some(1_000), Some(19_000));
    assert!(
        matches!(&miss, Some(ServerEvent::KvCacheMiss { reason, harness_caused: true, message, .. })
        if reason == "prefix_changed" && message.contains("canonical input item index 1")),
        "{miss:?}"
    );
    drop(restored);

    let mut restored = Agent::new(Arc::new(Dialect::Anthropic), Registry::empty());
    restored.restore_session(&id).unwrap();
    restored.begin_kv_cache_monitor_request(&event, "claude-opus-5-5");
    let miss = restored.finish_kv_cache_monitor_request(0, Some(0), Some(20_000));
    assert!(
        matches!(&miss, Some(ServerEvent::KvCacheMiss { reason, message, .. })
        if reason == "zero_read" && message.contains("comparable canonical provider input unavailable")),
        "{miss:?}"
    );
}

#[tokio::test]
async fn reload_factory_reuses_the_tool_surface_and_reports_the_first_cache_loss() {
    let _guard = crate::storage::lock_test_env();
    let home = super::cold_cache::TestHome(
        jcode_env::var_os("JCODE_HOME"),
        tempfile::tempdir().unwrap(),
    );
    crate::env::set_var("JCODE_HOME", home.1.path());
    crate::config::Config::invalidate_cache();

    let dialect = Dialect::Anthropic;
    let provider = Arc::new(dialect);
    let model = provider.model();
    let mut agent = Agent::new_with_initial_working_dir(
        provider.clone(),
        registry(false).await,
        home.1.path().to_str(),
    );
    append_text(&mut agent, Role::User, "Turn interrupted by reload.");
    let before = request(&mut agent, dialect).await;
    let signature = super::super::cache_request::kv_cache_request_event(
        &[Message::user("Turn interrupted by reload.")],
        &agent.tool_definitions().await,
        "instructions",
        &[],
    );
    agent.begin_kv_cache_monitor_request(&signature, &model);
    assert!(
        agent
            .finish_kv_cache_monitor_request(4, Some(330_000), Some(11_000))
            .is_none()
    );
    agent.session.save().unwrap();
    let id = agent.session_id().to_owned();
    drop(agent);

    let mut restored = Agent::new_with_session(
        provider,
        Registry::empty(),
        Session::load(&id).unwrap(),
        None,
    );
    restored.begin_kv_cache_monitor_request(&signature, &model);
    let miss = restored.finish_kv_cache_monitor_request(4, Some(13_562), Some(327_521));
    assert!(
        matches!(miss, Some(ServerEvent::KvCacheMiss { .. })),
        "{miss:?}"
    );
    let after_reload = request(&mut restored, dialect).await;
    assert_eq!(
        before["tools"], after_reload["tools"],
        "after factory reload"
    );
}
