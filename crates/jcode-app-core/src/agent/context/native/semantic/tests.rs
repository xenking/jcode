use super::*;
use crate::agent::turn_ownership::TurnOwnership;
use crate::auth::test_sandbox::AuthTestSandbox;
use crate::message::Message;
use crate::tool::{Registry, ToolExecutionMode};

fn session(id: &str) -> Session {
    Session::create_with_id(format!("session_semantic_{id}"), None, None)
}

fn pair(session: &mut Session, name: &str, id: &str, text: &str) {
    session.add_message(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            name: name.into(),
            id: id.into(),
            input: json!({"command":"private tool input"}),
            thought_signature: None,
        }],
    );
    session.add_message(Role::User, Message::tool_result(id, text, false).content);
}

fn bind(
    owner: &TurnOwnership,
    registry: &Registry,
    session: &mut Session,
    input: &Value,
) -> (Arc<BoundCall>, ToolContext) {
    let id = format!("context-{}", session.message_count());
    let request = super::super::ToolCall {
        name: "context".into(),
        id: id.clone(),
        input: input.clone(),
        ..Default::default()
    };
    let message_id = session.add_message(Role::Assistant, vec![request.to_tool_use_block()]);
    let ctx = ToolContext {
        session_id: session.id().into(),
        message_id: message_id.clone(),
        tool_call_id: id,
        working_dir: None,
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: ToolExecutionMode::AgentTurn,
    };
    let observer = owner.observer();
    let identity = observer.active().unwrap();
    (
        Arc::new(BoundCall {
            semantic: None,
            session: session.clone(),
            request,
            message_id,
            observer,
            identity,
            registry: registry.for_tool_subcall(),
            cold: false,
        }),
        ctx,
    )
}

fn query(query: &str, limit: usize, cursor: Value) -> Value {
    json!({"action":"search", "mode":"semantic", "query":query, "limit":limit, "cursor":cursor})
}

fn scores(windows: &[&str], signals: &[(&str, f32)]) -> RankedPassages {
    RankedPassages {
        scores: windows
            .iter()
            .map(|window| {
                signals
                    .iter()
                    .find_map(|(needle, value)| window.contains(needle).then_some(*value))
                    .unwrap_or(0.0)
            })
            .collect(),
        queue_ms: 0,
        question_trimmed: false,
    }
}

async fn injected(
    owner: &TurnOwnership,
    registry: &Registry,
    session: &mut Session,
    input: Value,
    literal_distinct_signals: &'static [(&str, f32)],
) -> Result<Value> {
    let (call, ctx) = bind(owner, registry, session, &input);
    let result = run_with_score(
        call,
        input,
        ctx,
        "fixture-model-1".into(),
        Duration::from_secs(5),
        move |windows, question, _, _| {
            assert!(!windows.iter().any(|window| window.contains(question)));
            Ok(scores(windows, literal_distinct_signals))
        },
    )
    .await?;
    Ok(serde_json::from_str(&result.output)?)
}

fn restore(session: &Session, hit: &Value) -> Result<Value> {
    let result = navigation::run(
        session,
        &CompactionManager::new(),
        super::super::Surface::Sources,
        false,
        &hit["restore"],
    )?;
    Ok(serde_json::from_str(&result)?)
}

#[tokio::test]
async fn semantic_search_finds_paraphrase_restores_utf8_and_keeps_exact_first() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut session = session("paraphrase");
    let owner = TurnOwnership::default();
    let _lease = owner.claim(session.id())?;
    let registry = Registry::native_context_test_registry().await;
    let artifact = "🦀 worker exits after upload watchdog expires\nRestarted by supervisor.";
    pair(&mut session, "agentgrep", "prior", artifact);
    pair(
        &mut session,
        "read",
        "literal",
        "\u{0418}\u{0437}-\u{0437}\u{0430} \u{0447}\u{0435}\u{0433}\u{043e} \u{0442}\u{0430}\u{0439}\u{043c}\u{0435}\u{0440} \u{043e}\u{0431}\u{043e}\u{0440}\u{0432}\u{0430}\u{043b} \u{043e}\u{0442}\u{043f}\u{0440}\u{0430}\u{0432}\u{043a}\u{0443}?",
    );
    pair(
        &mut session,
        "read_result",
        "copy",
        "worker exits after upload watchdog private copy",
    );
    session.add_message(
        Role::Assistant,
        vec![ContentBlock::AnthropicThinking {
            thinking: "worker exits after upload watchdog private thoughts".into(),
            signature: "opaque".into(),
        }],
    );
    let first = injected(
        &owner,
        &registry,
        &mut session,
        query("\u{0418}\u{0437}-\u{0437}\u{0430} \u{0447}\u{0435}\u{0433}\u{043e} \u{0442}\u{0430}\u{0439}\u{043c}\u{0435}\u{0440} \u{043e}\u{0431}\u{043e}\u{0440}\u{0432}\u{0430}\u{043b} \u{043e}\u{0442}\u{043f}\u{0440}\u{0430}\u{0432}\u{043a}\u{0443}?", 3, Value::Null),
        &[("upload watchdog", 1.0)],
    )
    .await?;
    assert_eq!(first["mode"], "semantic");
    assert_eq!(first["matches"][0]["reason"], "exact");
    assert_eq!(first["matches"][1]["excerpt"], artifact);
    assert_eq!(first["matches"][1]["historical_status"], "unverified");
    assert_eq!(first["matches"][1]["line_range"], json!([1, 2]));
    assert_eq!(
        first["matches"][1]["byte_range"],
        json!([0, artifact.len()])
    );
    assert_eq!(restore(&session, &first["matches"][1])?["text"], artifact);
    assert_eq!(first["matches"].as_array().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn semantic_search_cursor_freezes_the_prefix_and_rejects_other_queries_and_scopes()
-> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut history = session("page");
    let owner = TurnOwnership::default();
    let _lease = owner.claim(history.id())?;
    let registry = Registry::native_context_test_registry().await;
    history.add_message(Role::User, Message::user("binary resource missing").content);
    history.add_message(
        Role::User,
        Message::user("shared library could not load").content,
    );
    let scores = &[
        ("binary resource", 1.0),
        ("shared library", 0.8),
        ("too late", 1.0),
    ];
    let first = injected(
        &owner,
        &registry,
        &mut history,
        query("\u{041f}\u{043e}\u{0447}\u{0435}\u{043c}\u{0443} \u{0437}\u{0430}\u{0432}\u{0435}\u{0440}\u{0448}\u{0438}\u{043b}\u{0441}\u{044f} \u{0437}\u{0430}\u{043f}\u{0443}\u{0441}\u{043a}?", 1, Value::Null),
        scores,
    )
    .await?;
    let next = first["next"].clone();
    assert!(next.is_string());
    history.add_message(Role::User, Message::user("too late").content);
    let last = injected(
        &owner,
        &registry,
        &mut history,
        query("\u{041f}\u{043e}\u{0447}\u{0435}\u{043c}\u{0443} \u{0437}\u{0430}\u{0432}\u{0435}\u{0440}\u{0448}\u{0438}\u{043b}\u{0441}\u{044f} \u{0437}\u{0430}\u{043f}\u{0443}\u{0441}\u{043a}?", 1, next.clone()),
        scores,
    )
    .await?;
    assert_eq!(first["matches"][0]["excerpt"], "binary resource missing");
    assert_eq!(
        last["matches"][0]["excerpt"],
        "shared library could not load"
    );
    assert!(last["next"].is_null());
    assert!(
        injected(
            &owner,
            &registry,
            &mut history,
            query("\u{0414}\u{0440}\u{0443}\u{0433}\u{0430}\u{044f} \u{043f}\u{0440}\u{0438}\u{0447}\u{0438}\u{043d}\u{0430}?", 1, next.clone()),
            scores
        )
        .await
        .is_err()
    );

    let mut other = session("other");
    let other_owner = TurnOwnership::default();
    let _other_lease = other_owner.claim(other.id())?;
    other.add_message(Role::User, Message::user("binary resource missing").content);
    other.add_message(
        Role::User,
        Message::user("shared library could not load").content,
    );
    assert!(
        injected(
            &other_owner,
            &registry,
            &mut other,
            query("\u{041f}\u{043e}\u{0447}\u{0435}\u{043c}\u{0443} \u{0437}\u{0430}\u{0432}\u{0435}\u{0440}\u{0448}\u{0438}\u{043b}\u{0441}\u{044f} \u{0437}\u{0430}\u{043f}\u{0443}\u{0441}\u{043a}?", 1, next.clone()),
            scores
        )
        .await
        .is_err()
    );
    assert!(restore(&other, &first["matches"][0]).is_err());

    let mut changed: Vec<_> = history.iter_messages().cloned().collect();
    changed[0].content = Message::user("replacement binary resource").content;
    history.replace_messages(changed);
    assert!(
        injected(
            &owner,
            &registry,
            &mut history,
            query("\u{041f}\u{043e}\u{0447}\u{0435}\u{043c}\u{0443} \u{0437}\u{0430}\u{0432}\u{0435}\u{0440}\u{0448}\u{0438}\u{043b}\u{0441}\u{044f} \u{0437}\u{0430}\u{043f}\u{0443}\u{0441}\u{043a}?", 1, next),
            scores
        )
        .await
        .is_err()
    );
    assert!(restore(&history, &first["matches"][0]).is_err());
    Ok(())
}

#[tokio::test]
async fn semantic_sampling_reaches_old_and_recent_tails_in_long_history() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut session = session("long");
    let owner = TurnOwnership::default();
    let _lease = owner.claim(session.id())?;
    let registry = Registry::native_context_test_registry().await;
    let repeated = "identical worker output. ".repeat(220);
    pair(
        &mut session,
        "agentgrep",
        "old",
        &format!("{repeated}\nancient deadline aftermath"),
    );
    for index in 0..550 {
        pair(
            &mut session,
            "agentgrep",
            &format!("filler-{index}"),
            "unrelated deployment record",
        );
    }
    pair(
        &mut session,
        "agentgrep",
        "new",
        &format!("{repeated}\nrecent transport failure"),
    );
    let page = injected(
        &owner,
        &registry,
        &mut session,
        query("\u{041f}\u{043e}\u{0447}\u{0435}\u{043c}\u{0443} \u{043e}\u{0431}\u{043e}\u{0440}\u{0432}\u{0430}\u{043b}\u{0430}\u{0441}\u{044c} \u{0437}\u{0430}\u{0434}\u{0430}\u{0447}\u{0430}?", 2, Value::Null),
        &[("ancient deadline", 1.0), ("recent transport", 0.8)],
    )
    .await?;
    assert_eq!(page["scan_limited"], true);
    assert!(
        page["matches"][0]["excerpt"]
            .as_str()
            .unwrap()
            .contains("ancient deadline")
    );
    assert!(
        page["matches"][1]["excerpt"]
            .as_str()
            .unwrap()
            .contains("recent transport")
    );
    assert_eq!(
        restore(&session, &page["matches"][0])?["text"],
        page["matches"][0]["excerpt"]
    );
    assert_eq!(
        restore(&session, &page["matches"][1])?["text"],
        page["matches"][1]["excerpt"]
    );
    Ok(())
}

fn write_artifact(session: &Session, text: &str) -> Result<(std::path::PathBuf, String)> {
    let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
    let folder = crate::session::tool_result_dir(session.id())?;
    std::fs::create_dir_all(&folder)?;
    let path = folder.join(&digest);
    std::fs::write(&path, text)?;
    let receipt = format!(
        "Result stored ({} bytes): result:{digest}. Use read_result.",
        text.len()
    );
    Ok((path, receipt))
}

#[tokio::test]
async fn semantic_artifact_uses_verified_original_and_redacted_restore_coordinates() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut session = session("artifact");
    let owner = TurnOwnership::default();
    let _lease = owner.claim(session.id())?;
    let registry = Registry::native_context_test_registry().await;
    let original = "password=fixture-secret\n🦀 watchdog closed the transport";
    let (path, receipt) = write_artifact(&session, original)?;
    pair(&mut session, "agentgrep", "artifact", &receipt);
    let result = injected(
        &owner,
        &registry,
        &mut session,
        query("\u{041f}\u{043e}\u{0447}\u{0435}\u{043c}\u{0443} \u{043f}\u{0440}\u{0435}\u{0440}\u{0432}\u{0430}\u{043b}\u{043e}\u{0441}\u{044c} \u{0441}\u{043e}\u{0435}\u{0434}\u{0438}\u{043d}\u{0435}\u{043d}\u{0438}\u{0435}?", 1, Value::Null),
        &[("watchdog closed", 1.0)],
    )
    .await?;
    let hit = &result["matches"][0];
    assert_eq!(hit["kind"], "artifact");
    assert_eq!(hit["redacted"], true);
    assert_eq!(hit["coordinate_space"], "redacted_restore");
    assert!(hit["read_result"]["handle"].is_string());
    assert!(!hit["excerpt"].as_str().unwrap().contains("fixture-secret"));
    assert_eq!(restore(&session, hit)?["text"], hit["excerpt"]);

    std::fs::remove_file(path)?;
    let result = injected(
        &owner,
        &registry,
        &mut session,
        query("\u{041f}\u{043e}\u{0447}\u{0435}\u{043c}\u{0443} \u{043f}\u{0440}\u{0435}\u{0440}\u{0432}\u{0430}\u{043b}\u{043e}\u{0441}\u{044c} \u{0441}\u{043e}\u{0435}\u{0434}\u{0438}\u{043d}\u{0435}\u{043d}\u{0438}\u{0435}?", 1, Value::Null),
        &[("watchdog closed", 1.0)],
    )
    .await?;
    assert_eq!(result["matches"], json!([]));
    assert_eq!(result["unavailable"], 1);
    assert_eq!(result["incomplete"], true);
    assert!(restore(&session, hit).is_err());
    Ok(())
}

#[tokio::test]
async fn semantic_timeout_returns_a_marked_literal_fallback() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut session = session("timeout");
    let owner = TurnOwnership::default();
    let _lease = owner.claim(session.id())?;
    let registry = Registry::native_context_test_registry().await;
    pair(&mut session, "read", "literal", "failure ERR_9029");
    pair(
        &mut session,
        "read",
        "candidate",
        "watchdog closed the transport",
    );
    let input = query("ERR_9029", 5, Value::Null);
    let (call, ctx) = bind(&owner, &registry, &mut session, &input);
    let result = run_with_score(
        call,
        input,
        ctx,
        "local-1".into(),
        Duration::from_millis(10),
        |_, _, stopped, _| {
            for _ in 0..250 {
                if stopped() {
                    return Err("timeout");
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            panic!("semantic deadline did not reach the inference callback");
        },
    )
    .await?;
    let page: Value = serde_json::from_str(&result.output)?;
    assert_eq!(page["mode"], "exact_fallback");
    assert!(page["fallback"].is_string());
    assert_eq!(page["matches"].as_array().unwrap().len(), 1);
    assert_eq!(page["matches"][0]["excerpt"], "failure ERR_9029");
    assert_eq!(page["incomplete"], true);
    Ok(())
}

#[tokio::test]
async fn semantic_search_revalidates_artifact_and_authority_after_scoring() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    for revoke in [true, false] {
        let mut session = session(if revoke { "revoke" } else { "delete" });
        let owner = TurnOwnership::default();
        let _lease = owner.claim(session.id())?;
        let registry = Registry::native_context_test_registry().await;
        let (file, receipt) = write_artifact(&session, "watchdog closed the transport")?;
        pair(&mut session, "agentgrep", "artifact", &receipt);
        let input = query(
            "\u{041f}\u{043e}\u{0447}\u{0435}\u{043c}\u{0443} \u{043e}\u{0431}\u{043e}\u{0440}\u{0432}\u{0430}\u{043b}\u{043e}\u{0441}\u{044c} \u{0441}\u{043e}\u{0435}\u{0434}\u{0438}\u{043d}\u{0435}\u{043d}\u{0438}\u{0435}?",
            1,
            Value::Null,
        );
        let (call, ctx) = bind(&owner, &registry, &mut session, &input);
        let (entered, paused) = tokio::sync::oneshot::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let running = tokio::spawn(run_with_score(
            call,
            input,
            ctx,
            "fixture".into(),
            Duration::from_secs(8),
            move |windows, _, _, _| {
                if entered.send(()).is_err() || resume.recv_timeout(Duration::from_secs(4)).is_err()
                {
                    return Err("fixture coordination failed");
                }
                Ok(scores(windows, &[("watchdog", 1.0)]))
            },
        ));
        tokio::time::timeout(Duration::from_secs(4), paused).await??;
        // A writer can acquire the manager while neural ranking is in progress.
        let compaction = registry.compaction();
        let guard = tokio::time::timeout(Duration::from_secs(1), compaction.write()).await?;
        drop(guard);
        let policy = if revoke {
            Some(crate::tool::register_session_tool_policy(
                session.id(),
                None,
                [super::super::READER.to_owned()].into_iter().collect(),
            ))
        } else {
            std::fs::remove_file(file)?;
            None
        };
        release.send(())?;
        assert!(running.await?.is_err());
        drop(policy);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires activated local scorer weights"]
async fn semantic_search_real_runtime_finds_english_paraphrase_for_russian_query() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut session = session("real-runtime");
    let owner = TurnOwnership::default();
    let _lease = owner.claim(session.id())?;
    let registry = Registry::native_context_test_registry().await;
    for (id, text) in [
        (
            "deploy",
            "Release promotion failed due to malformed artifact metadata.",
        ),
        (
            "network",
            "The service could not connect because the DNS record pointed at the old cluster.",
        ),
        (
            "watchdog",
            "The worker was terminated because the upload watchdog deadline expired.",
        ),
        (
            "storage",
            "A database migration refused to run during a backup.",
        ),
        (
            "config",
            "An invalid configuration filename prevented startup.",
        ),
    ] {
        pair(&mut session, "agentgrep", id, text);
    }
    let input = query(
        "\u{041f}\u{043e}\u{0447}\u{0435}\u{043c}\u{0443} \u{043f}\u{0440}\u{043e}\u{0446}\u{0435}\u{0441}\u{0441} \u{0437}\u{0430}\u{0432}\u{0435}\u{0440}\u{0448}\u{0438}\u{043b}\u{0441}\u{044f} \u{0440}\u{0430}\u{043d}\u{044c}\u{0448}\u{0435}, \u{0447}\u{0435}\u{043c} \u{0437}\u{0430}\u{043a}\u{043e}\u{043d}\u{0447}\u{0438}\u{043b} \u{043e}\u{0442}\u{043f}\u{0440}\u{0430}\u{0432}\u{043a}\u{0443} \u{0434}\u{0430}\u{043d}\u{043d}\u{044b}\u{0445}?",
        2,
        Value::Null,
    );
    let (mut call, ctx) = bind(&owner, &registry, &mut session, &input);
    Arc::get_mut(&mut call).unwrap().semantic =
        Some(context_selection::ScoringSettings::from_environment());
    let tool = super::super::ContextTool {
        surface: super::super::Surface::Sources,
        semantic: true,
        call: Some(call),
    };
    let output = super::super::Tool::execute(&tool, input, ctx).await?;
    let result: Value = serde_json::from_str(&output.output)?;
    assert_eq!(result["mode"], "semantic", "{result}");
    assert!(
        result["matches"].as_array().unwrap().iter().any(|hit| {
            hit["excerpt"]
                .as_str()
                .is_some_and(|text| text.contains("watchdog deadline expired"))
        }),
        "{result}"
    );
    Ok(())
}

#[tokio::test]
async fn semantic_search_labels_a_reversed_decision_as_historical() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut session = session("rename");
    let owner = TurnOwnership::default();
    let _lease = owner.claim(session.id())?;
    let registry = Registry::native_context_test_registry().await;
    let earlier = "Keep the retry logic in src/legacy.rs.";
    let reversal =
        "Reverse the previous decision. The backoff implementation moved into src/retry_policy.rs.";
    session.add_message(Role::User, Message::user(earlier).content);
    session.add_message(Role::User, Message::user(reversal).content);
    let input = query("src/legacy.rs", 2, Value::Null);
    let page = injected(
        &owner,
        &registry,
        &mut session,
        input,
        &[("backoff implementation", 1.0)],
    )
    .await?;
    assert_eq!(page["matches"][0]["reason"], "exact");
    assert_eq!(page["matches"][0]["excerpt"], earlier);
    assert_eq!(page["matches"][0]["historical_status"], "unverified");
    assert_eq!(page["matches"][1]["excerpt"], reversal);
    assert_eq!(page["matches"][1]["historical_status"], "unverified");
    Ok(())
}

#[tokio::test]
async fn semantic_search_without_a_signal_does_not_claim_an_answer() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut session = session("negative");
    let owner = TurnOwnership::default();
    let _lease = owner.claim(session.id())?;
    let registry = Registry::native_context_test_registry().await;
    pair(
        &mut session,
        "agentgrep",
        "unrelated",
        "The path handles cache warmup.",
    );
    let input = query(
        "\u{041a}\u{0430}\u{043a}\u{043e}\u{0439} comorbidity identifier \u{043e}\u{043f}\u{0440}\u{0435}\u{0434}\u{0435}\u{043b}\u{0451}\u{043d} \u{0434}\u{043b}\u{044f} \u{044d}\u{0442}\u{043e}\u{0433}\u{043e} \u{0441}\u{043b}\u{0443}\u{0447}\u{0430}\u{044f}?",
        3,
        Value::Null,
    );
    let page = injected(&owner, &registry, &mut session, input, &[]).await?;
    assert_eq!(page["matches"], json!([]));
    assert_eq!(page["mode"], "exact_fallback");
    assert_eq!(page["incomplete"], true);
    assert!(page["next"].is_null());
    Ok(())
}
