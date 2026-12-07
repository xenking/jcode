//! The Context Window must describe what the provider receives. A synthetic
//! MCP tool carries a schema nobody else could produce, the real OpenAI
//! provider sends the request to a loopback endpoint, and the breakdown is
//! read from the same agent. Wire and breakdown have to agree on whether the
//! schema is in the request.

use super::worker_http_capture::{EnvGuard, fake_endpoint};
use super::*;
use jcode_session_types::{ContextBreakdown, ContextBreakdownKind};

const MARKER: &str = "zz_unique_schema_marker_41c7e";
const TOOL: &str = "mcp__fixture__lookup";

struct UniqueSchemaTool;

#[async_trait]
impl crate::tool::Tool for UniqueSchemaTool {
    fn name(&self) -> &str {
        TOOL
    }
    fn description(&self) -> &str {
        "Look up one fixture record."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {MARKER: {"type": "string", "description": "x".repeat(400)}},
        })
    }
    async fn execute(
        &self,
        _input: serde_json::Value,
        _ctx: crate::tool::ToolContext,
    ) -> Result<ToolOutput> {
        Ok(ToolOutput::new("ok"))
    }
}

fn dynamic_tokens(breakdown: &ContextBreakdown) -> Option<u64> {
    breakdown
        .categories
        .iter()
        .find(|category| category.kind == ContextBreakdownKind::DynamicTools)
        .and_then(|category| category.tokens)
}

fn reference_exchange() -> Vec<(Role, Vec<ContentBlock>)> {
    vec![
        (
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "call_search".into(),
                name: "mcp".into(),
                input: serde_json::json!({"action": "search", "query": "fixture"}),
                thought_signature: None,
            }],
        ),
        (
            Role::User,
            vec![
                ContentBlock::ToolResult {
                    tool_use_id: "call_search".into(),
                    content: "Found one tool.".into(),
                    is_error: None,
                },
                ContentBlock::ToolReference {
                    tool_use_id: "call_search".into(),
                    tool_name: TOOL.into(),
                },
            ],
        ),
    ]
}

struct Observed {
    tools_on_wire: bool,
    input_on_wire: bool,
    breakdown: ContextBreakdown,
}

async fn observe(mode: crate::config::McpToolsMode, referenced: bool) -> Observed {
    observe_with_snapshot(mode, referenced, false).await
}

async fn observe_with_snapshot(
    mode: crate::config::McpToolsMode,
    referenced: bool,
    snapshot: bool,
) -> Observed {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (base, rx) = fake_endpoint();
    let _env = EnvGuard::set(&[
        ("JCODE_RUNTIME_PROVIDER", "openai-api"),
        ("OPENAI_API_KEY", "sk-test"),
        ("JCODE_OPENAI_MODEL", "gpt-6.1-sol"),
        ("JCODE_OPENAI_API_BASE", &base),
        ("JCODE_OPENAI_TRANSPORT", "https"),
    ]);
    crate::config::invalidate_config_cache();
    let credentials = crate::auth::codex::CodexCredentials {
        access_token: "sk-test".into(),
        refresh_token: String::new(),
        id_token: None,
        account_id: None,
        expires_at: None,
    };
    let provider: Arc<dyn Provider> = Arc::new(jcode_provider_openai_runtime::OpenAIProvider::new(
        credentials,
    ));
    let registry = Registry::new(provider.clone()).await;
    register_fake_deferred_mcp_surface(&registry).await;
    registry
        .register(TOOL.into(), Arc::new(UniqueSchemaTool))
        .await;
    let mut agent = Agent::new(provider, registry);
    agent.tool_lock.set_mcp_mode(mode);
    if referenced {
        for (role, mut content) in reference_exchange() {
            if snapshot && role == Role::User {
                let tool = ToolDefinition::new(
                    TOOL,
                    "Look up one fixture record.",
                    serde_json::json!({
                        "type": "object",
                        "properties": {MARKER: {"type": "string", "description": "x".repeat(400)}},
                    }),
                )
                .deferred();
                crate::provider::openai_request::freeze_deferred_tools(&mut content, &[tool]);
            }
            agent.add_message(role, content);
        }
    }
    let mut capture = tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(15)));
    let body = tokio::select! {
        result = &mut capture => result.unwrap().expect("capture provider request"),
        _ = agent.run_once_capture("inspect tools") => capture.await.unwrap().expect("capture provider request"),
    };
    let on_wire = |key: &str| body[key].to_string().contains(MARKER);
    let observed = Observed {
        tools_on_wire: on_wire("tools"),
        input_on_wire: on_wire("input"),
        breakdown: agent.inspect_context_breakdown(false, false).await,
    };
    crate::config::invalidate_config_cache();
    observed
}

#[tokio::test]
async fn frozen_schema_is_not_also_counted_as_conversation() {
    let frozen = observe_with_snapshot(crate::config::McpToolsMode::Auto, true, true).await;
    assert!(frozen.input_on_wire);
    let conversation = frozen.breakdown.conversation.as_ref().unwrap();
    assert!(
        conversation
            .parts
            .iter()
            .all(|part| part.kind != jcode_message_types::ConversationPart::ProviderNative)
    );
    assert!(dynamic_tokens(&frozen.breakdown).is_some_and(|tokens| tokens >= 100));
}

/// Native deferral keeps the schema off the wire until a reference loads it.
/// The breakdown says so with a zero that names what is waiting, not silence.
#[tokio::test]
async fn deferred_mcp_schema_is_on_demand_until_a_reference_loads_it() {
    let waiting = observe(crate::config::McpToolsMode::Auto, false).await;
    assert!(!waiting.tools_on_wire && !waiting.input_on_wire);
    assert_eq!(dynamic_tokens(&waiting.breakdown), Some(0));
    let on_demand = waiting
        .breakdown
        .on_demand_tools
        .expect("a live session knows what is on demand");
    assert_eq!(on_demand.mcp_tools, 1);
    assert!(
        on_demand.estimated_tokens >= 100,
        "the unique 400 byte schema must be priced: {on_demand:?}"
    );

    let loaded = observe(crate::config::McpToolsMode::Auto, true).await;
    assert!(!loaded.tools_on_wire, "references load below the prefix");
    assert!(loaded.input_on_wire, "the referenced schema is on the wire");
    assert!(dynamic_tokens(&loaded.breakdown).is_some_and(|tokens| tokens >= 100));
    assert_eq!(
        loaded.breakdown.on_demand_tools.map(|d| d.mcp_tools),
        Some(0),
        "a loaded tool is not also on demand"
    );
}

#[tokio::test]
async fn eager_mcp_schema_is_charged_and_nothing_is_on_demand() {
    let eager = observe(crate::config::McpToolsMode::Eager, false).await;
    assert!(eager.tools_on_wire);
    assert!(dynamic_tokens(&eager.breakdown).is_some_and(|tokens| tokens >= 100));
    assert_eq!(
        eager.breakdown.on_demand_tools.map(|d| d.mcp_tools),
        Some(0)
    );
}

/// The fixed `mcp` search surface keeps per-server definitions out of the
/// request on every provider. They are still reachable, so they are counted
/// as waiting rather than reported as absent.
#[tokio::test]
async fn fixed_surface_counts_hidden_mcp_tools_as_on_demand() {
    let hidden = observe(crate::config::McpToolsMode::OnDemand, false).await;
    assert!(!hidden.tools_on_wire && !hidden.input_on_wire);
    let on_demand = hidden.breakdown.on_demand_tools.expect("counted");
    assert_eq!(on_demand.mcp_tools, 1);
    // The transcript carries a short announcement naming the late tool. It is
    // real request text and stays in the MCP row, but it is not the schema.
    assert!(
        dynamic_tokens(&hidden.breakdown).is_some_and(|tokens| tokens < on_demand.estimated_tokens),
        "{:?} vs {on_demand:?}",
        dynamic_tokens(&hidden.breakdown)
    );
}

/// The payload is counts only. A schema, name or description in it would
/// leak connector details to every client that reads the breakdown.
#[tokio::test]
async fn on_demand_payload_is_counts_only() {
    let waiting = observe(crate::config::McpToolsMode::Auto, false).await;
    let wire = serde_json::to_string(&waiting.breakdown).unwrap();
    for secret in [MARKER, "fixture", "Look up one fixture record"] {
        assert!(!wire.contains(secret), "breakdown leaked {secret}");
    }
}
