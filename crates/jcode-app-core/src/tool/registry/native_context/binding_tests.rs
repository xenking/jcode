use super::*;
use crate::context_selection::{CallIntent, SelectionState};

fn source() -> ToolOutput {
    let mut body = String::from(
        "query: fixture\nmatches: 100 in 1 files\n\nsrc/lease.rs\n  symbols: 100 total, 100 matched, 0 other\n",
    );
    for n in 1..=100 {
        let symbol = match n {
            50 => "ensureSocketReady",
            97 => "handleLeaseLoss",
            _ => "fixture",
        };
        writeln!(
            body,
            "    - fn sample @ {n}-{n}\n      - @ {n} pub fn {symbol}() {{ /* synthetic */ }}"
        )
        .unwrap();
    }
    ToolOutput::new(body).with_title("agentgrep grep")
}

async fn bound(ctx: &ToolContext, word: &str, manager: &CompactionManager) -> Registry {
    let mut registry = registry().await;
    registry
        .register(
            "agentgrep".into(),
            Arc::new(FixtureTool("agentgrep", source())),
        )
        .await;
    registry.bind_native_context_reader(manager);
    let mut input = json!({"mode":"grep","query":"fixture"});
    input["intent"] = json!("wrong unrelated metadata");
    let intent = CallIntent::capture("agentgrep", &input, Some(word), None);
    registry.bind_native_context_selection(manager, ctx, intent, Arc::new(|| true), true);
    registry
}

fn configured(home: &std::path::Path, weight: &str) -> CompactionManager {
    std::fs::write(
        home.join("config.toml"),
        format!("[compaction]\nnative_context=\"digest\"\nnative_ranking=\"{weight}\"\n"),
    )
    .unwrap();
    crate::config::invalidate_config_cache();
    let mut manager = CompactionManager::new();
    manager.set_budget_for_model(100_000, "openai", "gpt-5");
    manager
}

#[tokio::test]
async fn passthrough_and_revoked_selection_record_only_the_guarded_view() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let state = jcode_env::EnvVarGuard::set("JCODE_HOME", home.path());
    let _trace = jcode_env::EnvVarGuard::set("JCODE_CONTEXT_SELECTION_TRACE", "1");
    let manager = configured(home.path(), "lexical");
    let ctx = context("rank-declined");
    let mut registry = bound(&ctx, "handleLeaseLoss", &manager).await;
    let raw = "unsummarizable fixture without a search header\n".repeat(140);
    registry
        .register(
            "agentgrep".into(),
            Arc::new(FixtureTool("agentgrep", ToolOutput::new(raw.clone()))),
        )
        .await;
    let input = json!({"query":"fixture"});
    let first = registry
        .execute("agentgrep", input.clone(), ctx.clone())
        .await
        .unwrap();
    let goal = CallIntent::capture("agentgrep", &input, Some("handleLeaseLoss"), None);
    registry.bind_native_context_selection(&manager, &ctx, goal, Arc::new(|| false), true);
    let second = registry.execute("agentgrep", input, ctx).await.unwrap();
    assert_eq!(first.output, second.output);
    assert!(!first.output.contains("Context digest ("));
    assert!(registry.take_last_selection().is_none());
    let trace = std::fs::read_to_string(home.path().join("context_selection_v1.jsonl")).unwrap();
    assert!(!trace.contains("unsummarizable"));
    assert!(!trace.contains("handleLeaseLoss"));
    let rows: Vec<crate::context_selection::Decision> = trace
        .lines()
        .map(|row| serde_json::from_str(row).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].state, SelectionState::Passthrough);
    assert_eq!(rows[1].state, SelectionState::Unavailable);
    assert_eq!(rows[0].volumes.original, Some(raw.len()));
    assert_eq!(rows[1].volumes.original, None);
    for row in rows {
        assert!(!row.available && !row.fallback_applied && row.exact_map().is_none());
        assert_eq!(row.volumes.shown, first.output.len());
        assert_eq!(row.volumes.saved_vs_stock, Some(0));
    }
    drop(state);
    crate::config::invalidate_config_cache();
}

#[tokio::test]
async fn parallel_reads_have_call_local_goals_and_true_line_coordinates() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let state = jcode_env::EnvVarGuard::set("JCODE_HOME", home.path());
    let manager = configured(home.path(), "lexical");
    let a = context("rank-parallel");
    let mut b = a.clone();
    b.tool_call_id = "other".into();
    let left = bound(&a, "handleLeaseLoss", &manager).await;
    let right = bound(&b, "ensureSocketReady", &manager).await;
    assert!(left.clone().native_context_reader.is_none());
    let input = json!({"mode":"grep","query":"fixture"});
    let (r1, r2) = tokio::join!(
        left.execute("agentgrep", input.clone(), a.clone()),
        right.execute("agentgrep", input.clone(), b.clone())
    );
    let (r1, r2) = (r1.unwrap(), r2.unwrap());
    let original = source().output;
    assert_eq!(receipt_handle(&r1.output), receipt_handle(&r2.output));
    let one = left.take_last_selection().unwrap();
    let two = right.take_last_selection().unwrap();
    assert_ne!(
        one.decision.identity.tool_call,
        two.decision.identity.tool_call
    );
    assert_eq!(
        one.decision.identity.source_revision,
        two.decision.identity.source_revision
    );
    for (result, record, symbol) in [(r1, one, "handleLeaseLoss"), (r2, two, "ensureSocketReady")] {
        let d = record.decision;
        assert_eq!(d.state, SelectionState::Applied);
        assert!(result.output.contains(symbol) && result.output.contains("src/lease.rs"));
        assert_eq!(d.volumes.shown, result.output.len());
        assert_eq!(d.candidates, 100);
        let r = d
            .ranges
            .iter()
            .find(|r| r.rank == Some(1) && r.shown_lines.is_some())
            .unwrap();
        let [start, end] = r.source_bytes.unwrap();
        let line = result
            .output
            .lines()
            .nth(r.shown_lines.unwrap()[0] - 1)
            .unwrap();
        assert_eq!(&original[start..end], line);
        assert!(line.contains(symbol));
    }
    let wrong = left.execute("agentgrep", input, b).await.unwrap();
    assert_eq!(wrong.output, original);
    assert!(left.take_last_selection().is_none());
    drop(state);
    crate::config::invalidate_config_cache();
}

#[tokio::test]
async fn empty_goal_reports_the_applied_digest_fallback_not_stock() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let state = jcode_env::EnvVarGuard::set("JCODE_HOME", home.path());
    let manager = configured(home.path(), "lexical");
    let ctx = context("rank-no-goal");
    let mut registry = bound(&ctx, "fixture", &manager).await;
    let intent = CallIntent::capture("agentgrep", &json!({}), None, None);
    registry.bind_native_context_selection(&manager, &ctx, intent, Arc::new(|| true), true);
    let result = registry
        .execute("agentgrep", json!({"mode":"grep"}), ctx.clone())
        .await
        .unwrap();
    let d = registry.take_last_selection().unwrap().decision;
    assert_eq!(d.state, SelectionState::Fallback);
    assert_eq!(d.effective, "digest");
    assert_eq!(d.fallback_reason.as_deref(), Some("empty_intent"));
    assert!(d.fallback_applied && d.available);
    assert_eq!(d.volumes.shown, result.output.len());
    assert!(result.output.len() < source().output.len());
    assert_eq!(
        crate::session::verified_context_original(
            &ctx.session_id,
            receipt_handle(&result.output),
            2 * 1024 * 1024
        )
        .unwrap(),
        source().output
    );
    drop(state);
    crate::config::invalidate_config_cache();
}

#[tokio::test]
async fn absent_checkpoint_records_fallback_and_keeps_reader_access() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let state = jcode_env::EnvVarGuard::set("JCODE_HOME", home.path());
    let _absent = jcode_env::EnvVarGuard::remove("JCODE_CONTEXT_SCORER_DIR");
    let manager = configured(home.path(), "neural");
    let ctx = context("rank-fallback");
    let registry = bound(&ctx, "handleLeaseLoss", &manager).await;
    let output = registry
        .execute("agentgrep", json!({"query":"fixture"}), ctx.clone())
        .await
        .unwrap();
    let d = registry.take_last_selection().unwrap().decision;
    assert_eq!(d.state, SelectionState::Fallback);
    assert_eq!(d.effective, "lexical");
    assert_eq!(d.fallback_reason.as_deref(), Some("no_checkpoint"));
    assert!(d.fallback_applied && output.output.contains("handleLeaseLoss"));
    let handle = receipt_handle(&output.output);
    assert_eq!(
        crate::session::verified_context_original(&ctx.session_id, handle, 2 * 1024 * 1024)
            .unwrap(),
        source().output
    );
    drop(state);
    crate::config::invalidate_config_cache();
}
