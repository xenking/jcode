//! End-to-end result budget and byte recovery through an actual stdio MCP peer.
use super::*;
use crate::mcp::{McpConfig, McpManager};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::json;

const PEER: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scripts/fixtures/codemode_result_mcp.py"
));

const OWNER_PROGRAM: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scripts/fixtures/codemode_owner.js"
));

fn ctx(session: &str) -> ToolContext {
    ToolContext {
        session_id: session.into(),
        message_id: "message".into(),
        tool_call_id: uuid::Uuid::new_v4().to_string(),
        working_dir: None,
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: ToolExecutionMode::Direct,
    }
}

async fn registry() -> Registry {
    let mut config = McpConfig::default();
    config.servers.insert(
        "fixture".into(),
        serde_json::from_value(json!({
            "command":"python3", "args":["-I", "-u", "-c", PEER], "shared":false, "timeout_secs":10
        }))
        .unwrap(),
    );
    let manager = Arc::new(RwLock::new(McpManager::with_config(config)));
    let (connected, failures) = manager.read().await.connect_all().await.unwrap();
    assert_eq!((connected, failures.len()), (1, 0), "{failures:?}");
    let registry = Registry::empty();
    *registry.compaction.write().await = CompactionManager::new().with_budget(200_000);
    registry
        .register(
            "codemode".into(),
            Arc::new(codemode::CodemodeTool::new(registry.downgrade())),
        )
        .await;
    registry
        .register(
            "read_result".into(),
            Arc::new(result_artifact::ReadResultTool),
        )
        .await;
    registry
        .reconcile_mcp_tools(crate::mcp::create_mcp_tools(manager).await)
        .await;
    registry
}

#[tokio::test]
async fn inline_boundary_and_spilled_preview_recover_full_text() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let registry = Registry::empty();
    registry
        .register(
            "read_result".into(),
            Arc::new(result_artifact::ReadResultTool),
        )
        .await;
    let session = "result-preview-boundary";
    let cap = result_artifact::INLINE_BYTES;
    let mut original = "begin\n".repeat(20);
    original.push_str(&"middle\n".repeat(2000));
    original.push_str(&"x".repeat(cap - original.len() - "\nerror: ошибка".len()));
    original.push_str("\nerror: ошибка");
    assert_eq!(original.len(), cap);

    let inline = registry
        .guard_context_overflow(session, ToolOutput::new(original.clone()), false)
        .await
        .unwrap();
    assert_eq!(inline.output, original);
    original.push('\n');

    let capped = registry
        .guard_context_overflow(session, ToolOutput::new(original.clone()), false)
        .await
        .unwrap();
    let handle = capped.structured.as_ref().unwrap()["handle"]
        .as_str()
        .unwrap();
    let (_, visible) = capped.output.split_once('\n').unwrap();
    let (selection, fragments) = visible.split_once('\n').unwrap();
    let (head, tail) = fragments.split_once("\n[…]\n").unwrap();
    let omitted = original.len() - head.len() - tail.len();
    assert!(selection.contains(&format!(
        "{} lines, {omitted} bytes omitted",
        original.lines().count()
    )));
    assert!(capped.output.len() < 600);
    assert!(tail.ends_with("error: ошибка\n"));
    let select = selection
        .split_once("select=")
        .unwrap()
        .1
        .trim_end_matches('.');
    let page = registry
        .execute(
            "read_result",
            json!({"handle":handle,"select":serde_json::from_str::<Value>(select).unwrap()}),
            ctx(session),
        )
        .await
        .unwrap()
        .structured
        .unwrap();
    assert_eq!(
        page["items"][0],
        original
            .lines()
            .nth(head.lines().count())
            .unwrap()
            .to_owned()
            + "\n"
    );

    let mut bytes = Vec::new();
    loop {
        let part = registry
            .execute(
                "read_result",
                json!({"handle":handle,"select":{"kind":"bytes","offset":bytes.len()}}),
                ctx(session),
            )
            .await
            .unwrap()
            .structured
            .unwrap();
        bytes.extend(STANDARD.decode(part["data"].as_str().unwrap()).unwrap());
        if part["next_offset"].is_null() {
            break;
        }
        assert_eq!(part["next_offset"], bytes.len());
    }
    assert_eq!(bytes, original.as_bytes());
}

#[test]
fn spooled_preview_matches_in_memory_preview_even_with_control_bytes() {
    use std::io::Write as _;

    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let session = "result-preview-spool";
    let original = format!("start\r\n{}\n\x1b[31mошибка\x1b[0m\n", "🚀".repeat(4096));
    let mut spool = result_artifact::spool(session).unwrap();
    spool.write_all(original.as_bytes()).unwrap();
    let spooled = result_artifact::save_spool(session, spool).unwrap();
    let saved = result_artifact::save(session, &original, None).unwrap();
    let preview = result_artifact::render(&spooled, 600);
    assert_eq!(spooled, saved);
    assert!(preview.contains("3 lines"));
    assert!(preview.contains(r"start\r"));
    assert!(preview.contains("ошибка"));
    assert!(!preview.contains('\x1b'));

    let compact = result_artifact::render(&spooled, 128);
    assert!(compact.contains(spooled["handle"].as_str().unwrap()));
    assert!(compact.contains("read_result"));
    assert!(compact.len() <= 128);
    assert!(!compact.contains("start"));

    let one_line = format!("x{}", "💡a".repeat(200));
    let single = result_artifact::save(session, &one_line, None).unwrap();
    let preview = result_artifact::render(&single, 600);
    assert!(preview.contains(r#"select={"kind":"bytes","offset":381}"#));
    assert!(preview.ends_with(&one_line[..381]));
}

#[tokio::test]
async fn large_result_roundtrip_via_mcp_and_codemode() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let registry = registry().await;
    let session = format!("result-fixture-{}", uuid::Uuid::new_v4());
    let script = registry
        .execute("codemode", json!({"code": OWNER_PROGRAM}), ctx(&session))
        .await
        .unwrap();
    println!(
        "owner program: {} model-visible bytes, 1 model tool call, 6 nested calls",
        script.output.len()
    );
    assert!(
        script.output.contains("\"total\": 100"),
        "{}",
        script.output
    );
    assert!(script.output.contains("\"0\": 34"));
    assert!(script.output.contains("[6 tool calls"));
    assert!(script.output.len() < 1400);

    let direct = registry
        .execute(
            "mcp__fixture__gitlab_api_get",
            json!({"path":"/api/v4/merge_requests?page=1"}),
            ctx(&session),
        )
        .await
        .unwrap();
    let descriptor = direct.structured.as_ref().unwrap();
    let handle = descriptor["handle"].as_str().unwrap();
    let expected = json!({"data": (0..100).map(|i| json!({"id":i,"project_id":i%3,"title":"🚀","body":"abcd ".repeat(1200)})).collect::<Vec<_>>()}).to_string();
    assert!(expected.len() > 600_000);
    assert_eq!(descriptor["bytes"], expected.len());
    assert_eq!(descriptor["keys"], json!(["data"]));
    assert!(direct.output.contains("Result stored") && direct.output.len() < 900);
    let dir = crate::session::tool_result_dir(&session).unwrap();
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        1,
        "same page only stored once"
    );

    let mut rebuilt = Vec::new();
    let mut calls = 0;
    let mut max_page_bytes = 0;
    loop {
        let part = registry.execute("read_result", json!({"handle":handle,"select":{"kind":"bytes", "offset":rebuilt.len(), "limit":4003}}), ctx(&session)).await.unwrap();
        let page = part.structured.unwrap();
        max_page_bytes = max_page_bytes.max(part.output.len());
        calls += 1;
        rebuilt.extend(STANDARD.decode(page["data"].as_str().unwrap()).unwrap());
        if page["next_offset"].is_null() {
            break;
        }
        assert_eq!(page["next_offset"], rebuilt.len());
    }
    assert_eq!(rebuilt, expected.as_bytes());
    assert!(max_page_bytes < 5600);
    println!(
        "direct: {} raw bytes, {} model-visible preview bytes, {calls} exact byte pages, largest page {max_page_bytes} model-visible bytes",
        expected.len(),
        direct.output.len()
    );

    let projection = registry.execute("codemode", json!({"code": format!("return (await tools.read_result({{handle:{handle:?},select:{{kind:'json',pointer:'/data',offset:98,limit:2,fields:['id','title']}}}})).items;")}), ctx(&session)).await.unwrap();
    assert!(projection.output.contains("\"id\": 99") && !projection.output.contains("body"));
    assert!(
        registry
            .execute(
                "read_result",
                json!({"handle":handle,"select":{"kind":"bytes"}}),
                ctx("other-session")
            )
            .await
            .is_err()
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn server_refusal_reaches_js_as_a_structured_error_and_can_be_repaired() {
    let registry = registry().await;
    let session = format!("result-refusal-{}", uuid::Uuid::new_v4());
    let code = r#"
const path = '/api/v4/merge_requests?reject=1&page=1';
try { await tools.mcp__fixture__gitlab_api_get({path}); return {unexpected:true}; }
catch (e) {
  const page = await tools.mcp__fixture__gitlab_api_get({path,fields:['id','title']});
  return {kind:e.kind, page:e.data.next_page, hint:e.message.includes('fields'), count:page.data.length};
}
"#;
    let response = registry
        .execute("codemode", json!({"code":code}), ctx(&session))
        .await
        .unwrap();
    println!(
        "refusal and repaired projection: {} model-visible bytes, 1 model tool call, 2 nested calls",
        response.output.len()
    );
    for value in [
        "\"count\": 100",
        "\"hint\": true",
        "\"page\": 2",
        "\"kind\": \"mcp_tool_error\"",
        "failed",
    ] {
        assert!(response.output.contains(value), "{}", response.output);
    }
    assert!(!crate::session::tool_result_dir(&session).unwrap().exists());
}
