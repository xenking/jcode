use super::*;
use crate::auth::test_sandbox::AuthTestSandbox;
use crate::compaction::native_context::event_ref;
use crate::message::{ContentBlock, Message, Role};

fn session() -> Session {
    Session::create_with_id("session_native_nav".into(), None, None)
}

fn pair(s: &mut Session, name: &str, id: &str, content: &str) {
    s.add_message(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: id.into(),
            name: name.into(),
            input: json!({"command":"private tool arguments"}),
            thought_signature: None,
        }],
    );
    s.add_message(Role::User, Message::tool_result(id, content, false).content);
}

fn query(session: &Session, input: Value) -> Result<Value> {
    let response = navigation::run(
        session,
        &CompactionManager::new(),
        Surface::Sources,
        false,
        &input,
    )?;
    Ok(serde_json::from_str(&response)?)
}

#[test]
fn search_cursors_and_restore_obey_ownership_revision_and_utf8() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut s = session();
    pair(&mut s, "bash", "first", "old error id 1");
    pair(&mut s, "bash", "second", "🦀 error id 2");
    let search = json!({"action":"search","query":"error id","limit":1});
    let first = query(&s, search.clone())?;
    let source = &first["matches"][0]["source"];
    let cursor = &first["next"];
    assert!(cursor.is_string());
    let restore = json!({"action":"restore","source":source,"limit":4});
    let page = query(&s, restore.clone())?;
    assert_eq!(page["text"], "🦀");
    assert_eq!(page["next"], 4);
    assert_eq!(page["incomplete"], true);
    assert!(query(&s, json!({"action":"restore","source":source,"offset":1})).is_err());
    s.add_message(Role::User, Message::user("Use a new path.").content);
    let tail = query(
        &s,
        json!({"action":"restore","source":source,"offset":page["next"]}),
    )?;
    assert_eq!(tail["text"], " error id 2");
    assert_eq!(tail["incomplete"], false);
    let later = query(
        &s,
        json!({"action":"search","query":"error id","cursor":cursor}),
    )?;
    assert_eq!(later["matches"][0]["excerpt"], "old error id 1");
    assert!(later["next"].is_null());
    let other = Session::create_with_id("session_other_nav".into(), None, None);
    assert!(query(&other, restore.clone()).is_err());
    s.truncate_messages(2);
    assert!(query(&s, restore.clone()).is_err());
    pair(&mut s, "bash", "second", "different id 3");
    assert!(query(&s, restore).is_err());
    Ok(())
}

#[test]
fn search_never_returns_reasoning_internal_data_or_a_copy_of_an_earlier_restore() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut s = session();
    s.add_message(
        Role::Assistant,
        vec![
            ContentBlock::ReasoningTrace {
                text: "hidden annotation".into(),
            },
            ContentBlock::Reasoning {
                text: "hidden chain".into(),
            },
        ],
    );
    s.add_message(
        Role::User,
        Message::user("<system-reminder>hidden reminder").content,
    );
    pair(&mut s, "context", "x", "hidden restored result");
    pair(&mut s, "read_result", "y", "hidden previous fragment");
    pair(
        &mut s,
        "bash",
        "a",
        "diagnostic DB_PASSWORD=dummy-secret-value kept",
    );
    for q in ["hidden", "private tool arguments", "dummy-secret-value"] {
        assert_eq!(
            query(&s, json!({"action":"search","query":q}))?["matches"],
            json!([])
        );
    }
    for i in 0..6 {
        let source = event_ref(&s, i).unwrap();
        assert!(query(&s, json!({"action":"restore","source":source})).is_err());
    }
    let page = query(&s, json!({"action":"restore","source":event_ref(&s,7)}))?;
    assert_eq!(page["redacted"], true);
    assert!(!page.to_string().contains("dummy-secret-value"));
    assert!(page["text"].as_str().unwrap().ends_with(" kept"));
    Ok(())
}

#[test]
fn missing_artifact_cannot_be_mistaken_for_a_verbatim_source() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut s = session();
    pair(
        &mut s,
        "bash",
        "a",
        &format!(
            "Context digest (65536 bytes): result:{}. Use read_result.\nfake summary",
            "a".repeat(64)
        ),
    );
    let results = query(&s, json!({"action":"search","query":"fake"}))?;
    assert_eq!(results["matches"], json!([]));
    assert_eq!(results["unavailable"], 1);
    assert_eq!(results["incomplete"], true);
    assert!(query(&s, json!({"action":"restore","source":event_ref(&s,1)})).is_err());
    assert!(query(&s, json!({"action":"restore","source":"result:../another"})).is_err());
    Ok(())
}

#[test]
fn restore_pages_control_characters_without_dropping_bytes() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut s = session();
    let payload = "\u{0002}a".repeat(6_000);
    pair(&mut s, "read", "id", &payload);
    let mut offset = 0;
    let mut all = String::new();
    loop {
        let page = query(
            &s,
            json!({"action":"restore","source":event_ref(&s,1),"offset":offset,"limit":100000}),
        )?;
        let text = page["text"].as_str().unwrap();
        assert!(!text.is_empty() && text.len() <= 4096);
        all.push_str(text);
        let Some(next) = page["next"].as_u64() else {
            break;
        };
        assert!(next > offset);
        offset = next;
    }
    assert_eq!(payload, all);
    Ok(())
}

#[test]
fn navigation_schema_excludes_fold_and_direct_request_is_rejected() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let s = session();
    let tool = ContextTool {
        surface: Surface::Sources,
        semantic: false,
        call: None,
    };
    assert_eq!(
        tool.parameters_schema()["properties"]["action"]["enum"],
        json!(["status", "search", "restore"])
    );
    let plain = tool.parameters_schema();
    assert!(plain["properties"].get("mode").is_none());
    let enabled = ContextTool {
        semantic: true,
        ..tool
    }
    .parameters_schema();
    assert_eq!(
        enabled["properties"]["mode"]["enum"],
        json!(["exact", "semantic"])
    );
    assert_eq!(
        enabled["properties"]["action"],
        plain["properties"]["action"]
    );

    assert!(query(&s,json!({"action":"fold","candidate":"arbitrary","topic":"x","summary":"claim","evidence":[]})).is_err());
    assert_eq!(
        query(&s, json!({"action":"status"}))?["candidates"],
        json!([])
    );
    assert!(query(&s, json!({"action":"search","query":"  "})).is_err());
    assert!(
        query(
            &s,
            json!({"action":"search","query":"ok","cursor":"fold/foreign"})
        )
        .is_err()
    );
    assert!(
        ContextRuntime::new(&CompactionConfig::default())
            .config
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn binding_dies_with_turn_or_revocation_and_rejects_nested_calls() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let session = session();
    let owner = crate::agent::turn_ownership::TurnOwnership::default();
    let lease = owner.claim(session.id())?;
    let input = json!({"action":"status"});
    let mut ctx = ToolContext {
        session_id: session.id().into(),
        message_id: "m".into(),
        tool_call_id: "id".into(),
        working_dir: None,
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: ToolExecutionMode::AgentTurn,
    };
    let call = BoundCall {
        semantic: None,
        request: ToolCall {
            name: NAME.into(),
            id: "id".into(),
            input: input.clone(),
            ..Default::default()
        },
        session,
        message_id: "m".into(),
        observer: owner.observer(),
        identity: lease.identity().clone(),
        registry: Registry::native_context_test_registry().await,
        cold: false,
    };
    call.authorize(&ctx, &input)?;
    assert!(call.authorize(&ctx, &json!({"action":"search"})).is_err());
    ctx.execution_mode = ToolExecutionMode::Direct;
    assert!(call.authorize(&ctx, &input).is_err());
    ctx.execution_mode = ToolExecutionMode::AgentTurn;
    ctx.tool_call_id = "other".into();
    assert!(call.authorize(&ctx, &input).is_err());
    ctx.tool_call_id = "id".into();
    ctx.session_id = "session_another".into();
    assert!(call.authorize(&ctx, &input).is_err());
    ctx.session_id = call.session.id().into();
    for denied in REQUIRED {
        crate::tool::set_session_tool_policy(
            &ctx.session_id,
            None,
            [denied.to_string()].into_iter().collect(),
        );
        let result = call.authorize(&ctx, &input);
        crate::tool::clear_session_tool_policy(&ctx.session_id);
        assert!(result.is_err());
    }
    let restricted = [NAME.to_owned(), READER.to_owned()];
    {
        let _registration = crate::tool::register_session_tool_policy(
            &ctx.session_id,
            Some(restricted.clone().into_iter().collect()),
            Default::default(),
        );
        assert!(call.authorize(&ctx, &input).is_err());
    }
    {
        let _registration =
            crate::tool::register_session_tool_policy(&ctx.session_id, None, Default::default());
        crate::tool::install_creation_ceiling(&ctx.session_id, Some(&restricted));
        assert!(call.authorize(&ctx, &input).is_err());
    }
    call.authorize(&ctx, &input)?;
    let mut changed = call.registry.for_tool_subcall();
    changed
        .bind_context_call(Arc::new(ContextTool {
            surface: Surface::Sources,
            semantic: false,
            call: None,
        }))
        .await;
    assert_eq!(changed.try_native_readers(), Some(false));
    call.authorize(&ctx, &input)?;
    drop(lease);
    let _new_lease = owner.claim(call.session.id())?;
    assert!(call.authorize(&ctx, &input).is_err());
    Ok(())
}

#[tokio::test]
async fn native_navigation_needs_the_original_readers_and_an_unclaimed_name() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    for name in REQUIRED {
        let registry = Registry::native_context_test_registry().await;
        let live = registry.for_tool_subcall();
        assert_eq!(live.try_native_readers(), Some(true));
        let replacement = Arc::new(ContextTool {
            surface: Surface::Sources,
            semantic: false,
            call: None,
        });
        registry.register(name.to_owned(), replacement).await;
        assert_eq!(live.try_native_readers(), Some(false));
    }
    Ok(())
}

#[test]
fn local_transcript_authority_does_not_transfer_with_identity_or_budget() -> Result<()> {
    let home = AuthTestSandbox::new()?;
    let s = session();
    assert!(!restricted_session(&s));
    let mut moved = s.clone();
    moved.apply_lineage(crate::session::Lineage {
        migration_epoch: 1,
        ..moved.lineage()
    });
    assert!(restricted_session(&moved));
    let mut hosted = s.clone();
    hosted.use_external_store();
    assert!(restricted_session(&hosted));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let overlay = crate::protocol::SessionToolConfig {
        enabled: Some(REQUIRED.into_iter().map(str::to_owned).collect()),
        ..Default::default()
    };
    crate::tool::sdk::configure(s.id(), "isolated-native-context", overlay, tx)?;
    let unavailable = restricted_session(&s);
    crate::tool::sdk::remove_session(s.id());
    assert!(unavailable);
    crate::server::harness_listener::federation::register_bound_session(home.root(), s.id());
    assert!(restricted_session(&s));
    Ok(())
}

#[test]
fn a_warm_fold_rechecks_file_identity_without_caching_text() -> Result<()> {
    use sha2::{Digest, Sha256};
    let _home = AuthTestSandbox::new()?;
    let s = session();
    let sid = s.id();
    let directory = crate::session::tool_result_dir(sid)?;
    std::fs::create_dir_all(&directory)?;
    let text = "verified release log".repeat(1000);
    let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
    let handle = format!("result:{digest}");
    let file = directory.join(digest);
    std::fs::write(&file, &text)?;
    let mut sources = sources::Sources::default();
    assert!(sources.available(sid, &handle));
    assert!(sources.available(sid, &handle));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        if metadata.ctime_nsec() != 0 && metadata.mtime_nsec() != 0 {
            assert_eq!(sources.reads, 1);
        }
    }
    std::fs::write(&file, text.replace("verified", "modified"))?;
    assert!(!sources.available(sid, &handle));
    std::fs::write(&file, &text)?;
    assert!(sources.available(sid, &handle));
    assert!(!sources.available("session_other_nav", &handle));
    assert!(sources.available(sid, &handle));
    std::fs::remove_file(file)?;
    assert!(!sources.available(sid, &handle));
    Ok(())
}

#[test]
fn status_counts_real_messages_and_only_offers_restorable_evidence() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut s = session();
    let payload = "release evidence entry ".repeat(1000);
    pair(&mut s, "read", "old", &payload);
    pair(&mut s, "read", "previous", "last reviewed");
    pair(&mut s, "read", "latest", "still active");
    let manager = CompactionManager::new();
    let status = |s: &Session| -> Result<Value> {
        Ok(serde_json::from_str(&navigation::run(
            s,
            &manager,
            Surface::Stages,
            false,
            &json!({"action":"status"}),
        )?)?)
    };
    let page = status(&s)?;
    assert!(page["history_estimate"].as_u64().unwrap() > 1000);
    assert_eq!(page["active_messages"], 6);
    assert_eq!(
        page["occupied_estimate"].as_u64().unwrap() + page["remaining_estimate"].as_u64().unwrap(),
        page["budget"]
    );
    assert_eq!(page["candidates"][0]["sources"], json!([event_ref(&s, 1)]));
    let result = query(
        &s,
        json!({"action":"restore","source":page["candidates"][0]["sources"][0]}),
    )?;
    assert!(
        result["text"]
            .as_str()
            .unwrap()
            .starts_with("release evidence entry ")
    );
    let mut broken = session();
    pair(
        &mut broken,
        "bash",
        "old",
        &format!(
            "Context digest (16000 bytes): result:{}. Use read_result.\n{}",
            "b".repeat(64),
            payload
        ),
    );
    pair(&mut broken, "read", "previous", "last reviewed");
    pair(&mut broken, "read", "latest", "still active");
    assert_eq!(status(&broken)?["candidates"], json!([]));
    Ok(())
}

#[tokio::test]
async fn independent_restore_rechecks_permissions_and_migration_epoch() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut session = session();
    pair(&mut session, "bash", "prior", "synthetic restore fixture");
    let input = json!({"action":"restore","source":event_ref(&session,1)});
    let owner = crate::agent::turn_ownership::TurnOwnership::default();
    let lease = owner.claim(session.id())?;
    let registry = Registry::native_context_test_registry().await;
    let ctx = ToolContext {
        session_id: session.id().into(),
        message_id: "restore_message".into(),
        tool_call_id: "restore_call".into(),
        working_dir: None,
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: ToolExecutionMode::AgentTurn,
    };
    let bind = |session: Session| ContextTool {
        surface: Surface::Sources,
        semantic: false,
        call: Some(Arc::new(BoundCall {
            semantic: None,
            request: ToolCall {
                name: NAME.into(),
                id: ctx.tool_call_id.clone(),
                input: input.clone(),
                ..Default::default()
            },
            session,
            message_id: ctx.message_id.clone(),
            observer: owner.observer(),
            identity: lease.identity().clone(),
            registry: registry.for_tool_subcall(),
            cold: false,
        })),
    };
    let tool = bind(session.clone());
    let restored = tool.execute(input.clone(), ctx.clone()).await?;
    let restored: Value = serde_json::from_str(&restored.output)?;
    assert_eq!(restored["text"], "synthetic restore fixture");
    {
        let _registration = crate::tool::register_session_tool_policy(
            &ctx.session_id,
            None,
            [TRANSCRIPT.to_string()].into_iter().collect(),
        );
        assert!(tool.execute(input.clone(), ctx.clone()).await.is_err());
    }
    tool.execute(input.clone(), ctx.clone()).await?;

    crate::storage::write_session_lease(&crate::storage::SessionLease {
        session_id: ctx.session_id.clone(),
        epoch: 1,
        away_host: Some("synthetic-peer".into()),
        repo_root: None,
        last_sync_snapshot: None,
        last_sync_head: None,
        updated_at: "synthetic timestamp".into(),
    })?;
    assert!(tool.execute(input.clone(), ctx.clone()).await.is_err());
    crate::storage::remove_session_lease(&ctx.session_id);
    tool.execute(input.clone(), ctx.clone()).await?;

    session.apply_lineage(crate::session::Lineage {
        migration_epoch: 1,
        ..session.lineage()
    });
    assert!(bind(session).execute(input, ctx.clone()).await.is_err());
    Ok(())
}

#[test]
fn independent_fork_navigation_only_returns_child_owned_rows() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut parent = session();
    pair(&mut parent, "read", "prior", "scope test parent");
    let parent_id = event_ref(&parent, 1).unwrap();
    let mut child = Session::create_with_id(
        "session_native_child".into(),
        Some(parent.id().into()),
        None,
    );
    child.inherit_history(&parent);
    let inherited_id = event_ref(&child, 1).unwrap();
    pair(&mut child, "read", "current", "scope test child");
    let result = query(&child, json!({"action":"search","query":"scope test"}))?;
    let matches = result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["excerpt"], "scope test child");
    let current = json!({"action":"restore","source":matches[0]["source"]});
    assert_eq!(query(&child, current.clone())?["text"], "scope test child");
    assert!(query(&parent, current).is_err());
    for id in [parent_id, inherited_id] {
        assert!(query(&child, json!({"action":"restore","source":id})).is_err());
    }
    Ok(())
}

#[test]
fn independent_search_pages_all_blocks_in_order() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut s = session();
    s.add_message(Role::User, Message::user("page token oldest").content);
    s.add_message(
        Role::Assistant,
        ["page token first", "page token second", "page token third"]
            .into_iter()
            .flat_map(|text| Message::user(text).content)
            .collect::<Vec<_>>(),
    );
    let mut cursor = Value::Null;
    for excerpt in [
        "page token first",
        "page token second",
        "page token third",
        "page token oldest",
    ] {
        let page = query(
            &s,
            json!({"action":"search","query":"page token","limit":1,"cursor":cursor}),
        )?;
        let matches = page["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["excerpt"], excerpt);
        let restore = json!({"action":"restore","source":matches[0]["source"]});
        assert_eq!(query(&s, restore)?["text"], excerpt);
        cursor = page["next"].clone();
    }
    assert!(cursor.is_null());
    Ok(())
}

#[test]
fn independent_search_excerpt_contains_literal_match_with_escaped_bytes() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut s = session();
    let needle = "\u{0002}".repeat(128);
    pair(&mut s, "read", "escaped", &needle);
    let page = query(&s, json!({"action":"search","query":needle}))?;
    let matches = page["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert!(matches[0]["excerpt"].as_str().unwrap().contains(&needle));
    Ok(())
}

#[test]
fn independent_fold_revalidates_protected_evidence_and_suffix() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut s = session();
    pair(
        &mut s,
        "read",
        "settled",
        &"settled verification evidence ".repeat(1000),
    );
    pair(&mut s, "read", "previous", "last reviewed");
    pair(&mut s, "read", "latest", "pending work");
    let manager = CompactionManager::new();
    let run = |session: &Session, input: &Value| {
        navigation::run(session, &manager, Surface::Stages, true, input)
    };
    let status: Value = serde_json::from_str(&run(&s, &json!({"action":"status"}))?)?;
    let candidate = &status["candidates"][0];
    let mut fold = json!({
        "action":"fold",
        "candidate":candidate["candidate"],
        "topic":"Settled checks",
        "summary":"The old check completed. Keep the latest work active.",
        "evidence":candidate["sources"],
    });
    let receipt = run(&s, &fold)?;
    assert!(receipt.contains("fold:"));
    let original_fold = fold.clone();
    fold["evidence"] = json!([event_ref(&s, 5)]);
    assert!(run(&s, &fold).is_err());
    s.add_message(
        Role::Assistant,
        vec![ContentBlock::AnthropicThinking {
            thinking: "provider-owned fixture".into(),
            signature: "opaque".into(),
        }],
    );
    assert!(run(&s, &original_fold).is_err());
    Ok(())
}

#[test]
fn strict_context_binding_normalizes_only_nullable_optional_arguments() {
    let tool = ContextTool {
        surface: Surface::Stages,
        semantic: true,
        call: None,
    };
    let args = json!({"action":"status","offset":null,"mode":null,"cursor":null,"query":null,"topic":null});
    let mut request = ToolCall {
        name: NAME.into(),
        input: args,
        ..Default::default()
    };
    assert_eq!(
        tool.normalized_request(&request).input,
        json!({"action":"status"})
    );
    request.name = "functions.context".into();
    assert_eq!(tool.normalized_request(&request).name, NAME);
    request.input = json!({"action":null,"unknown":null,"limit":5});
    assert_eq!(tool.normalized_request(&request).input, request.input);
}

#[test]
fn fold_hit_restores_its_own_text_and_missing_first_artifact_preserves_next_source() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let mut s = session();
    let mut manager = CompactionManager::new();
    let text = format!(
        "Context digest (16000 bytes): result:{}. Use read_result.\n{}",
        "a".repeat(64),
        "missing evidence\n".repeat(300)
    );
    pair(&mut s, "bash", "missing", &text);
    pair(&mut s, "read", "valid", &"surviving fact ".repeat(500));
    pair(&mut s, "read", "recent", "reviewed");
    pair(&mut s, "read", "last", "pending");
    let offer = manager
        .native_context_offers(&s)
        .into_iter()
        .next()
        .unwrap();
    let summary = "Summary contains only one unique-fact. Check live files.";
    let topic =
        "Résumé of the completed review using a long bounded heading to test the byte cursor";
    let input = json!({"action":"fold","candidate":offer.candidate,"topic":topic,
        "summary":summary,"evidence":offer.sources});
    s.add_message(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            name: NAME.into(),
            id: "f".into(),
            input,
            thought_signature: None,
        }],
    );
    let receipt = manager
        .prepare_native_fold(&s, &offer.candidate, topic, summary, &offer.sources, |_| {
            true
        })
        .map_err(anyhow::Error::msg)?;
    s.add_message(
        Role::User,
        Message::tool_result("f", &receipt.text(), false).content,
    );
    manager.refresh_native_context(&mut s, true, true, |_| true)?;
    let run = |input: Value| -> Result<Value> {
        Ok(serde_json::from_str(&navigation::run(
            &s,
            &manager,
            Surface::Stages,
            true,
            &input,
        )?)?)
    };
    let search = run(json!({"action":"search","query":"unique-fact"}))?;
    let hit = &search["matches"][0];
    assert_eq!(hit["kind"], "fold");
    let page = run(json!({"action":"restore","source":hit["source"],"offset":hit["offset"]}))?;
    assert!(
        page["text"]
            .as_str()
            .unwrap()
            .starts_with(hit["excerpt"].as_str().unwrap())
    );
    let block = manager.native_context_blocks(&s)[0];
    let page = run(json!({"action":"restore","source":block.id}))?;
    assert_eq!(page["unavailable_sources"], json!([event_ref(&s, 1)]));
    assert_eq!(page["source"], json!(event_ref(&s, 3)));
    assert!(page["text"].as_str().unwrap().starts_with("surviving fact"));
    assert_eq!(page["incomplete"], true);
    Ok(())
}
