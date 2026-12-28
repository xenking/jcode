use super::*;
use std::sync::Mutex;

const BAD: &str = "mcp__test__bad";
const OTHER_BAD: &str = "mcp__test__other_bad";
const GOOD: &str = "mcp__test__good";

#[derive(Clone, Copy)]
enum RejectionTransport {
    Preflight,
    StreamError,
    StreamEvent,
}

struct Request {
    tools: Vec<String>,
    messages: Vec<Message>,
}

#[derive(Clone)]
struct RejectingProvider {
    transport: RejectionTransport,
    bad: Vec<&'static str>,
    unrelated: bool,
    requests: Arc<Mutex<Vec<Request>>>,
}

#[async_trait]
impl Provider for RejectingProvider {
    async fn complete(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        _system: &str,
        _resume_session_id: Option<&str>,
    ) -> Result<EventStream> {
        use crate::provider::openai_request as wire;
        let mut input = wire::build_responses_input(messages);
        wire::insert_additional_tools(&mut input, messages, tools);
        let wire_tools: Vec<String> = wire::build_tools(tools)
            .iter()
            .chain(
                input
                    .iter()
                    .filter(|item| item["type"] == "additional_tools")
                    .flat_map(|item| item["tools"].as_array().into_iter().flatten()),
            )
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect();
        let bad_tool = self
            .bad
            .iter()
            .find(|name| wire_tools.iter().any(|tool| tool == **name));
        self.requests.lock().unwrap().push(Request {
            tools: wire_tools,
            messages: messages.to_vec(),
        });
        let rejection = if self.unrelated {
            Some("OpenAI API error 400 Bad Request: invalid max_output_tokens".to_owned())
        } else {
            bad_tool.map(|name| {
                format!("Invalid schema for function '{name}': rejected test construct.")
            })
        };
        let events = match (self.transport, rejection) {
            (RejectionTransport::Preflight, Some(message)) => {
                let body = serde_json::json!({"error": {"message": message, "code": "invalid_function_parameters"}});
                anyhow::bail!("OpenAI API error 400 Bad Request: {body}");
            }
            (RejectionTransport::StreamError, Some(message)) => vec![Err(anyhow::anyhow!(message))],
            (RejectionTransport::StreamEvent, Some(message)) => vec![
                Ok(StreamEvent::ConnectionType {
                    connection: "https/sse".into(),
                }),
                Ok(StreamEvent::ResolvedModel {
                    model: "mock-schema".into(),
                }),
                Ok(StreamEvent::Error {
                    message,
                    retry_after_secs: None,
                }),
            ],
            (_, None) => vec![
                Ok(StreamEvent::TextDelta("completed".into())),
                Ok(StreamEvent::MessageEnd {
                    stop_reason: Some("end_turn".into()),
                }),
            ],
        };
        Ok(Box::pin(futures::stream::iter(events)))
    }

    fn name(&self) -> &str {
        "mock-schema"
    }

    fn supports_compaction(&self) -> bool {
        true
    }

    fn supports_deferred_tools(&self) -> bool {
        true
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

async fn fixture(
    transport: RejectionTransport,
    bad: &[&'static str],
    unrelated: bool,
) -> (Agent, Arc<RejectingProvider>) {
    let provider = Arc::new(RejectingProvider {
        transport,
        bad: bad.to_vec(),
        unrelated,
        requests: Arc::default(),
    });
    let registry = Registry::new(provider.clone()).await;
    for name in [GOOD, BAD, OTHER_BAD]
        .into_iter()
        .chain(bad.iter().copied().filter(|name| name.starts_with("mcp__")))
    {
        registry
            .register(name.into(), Arc::new(FakeMcpTool { name: name.into() }))
            .await;
    }
    let mut agent = Agent::new(provider.clone(), registry);
    agent
        .tool_lock
        .set_mcp_mode(crate::config::McpToolsMode::Eager);
    (agent, provider)
}

fn assert_tools(request: &Request, present: &[&str], absent: &[&str]) {
    for name in present {
        assert!(
            request.tools.iter().any(|tool| tool == name),
            "missing {name}"
        );
    }
    for name in absent {
        assert!(
            !request.tools.iter().any(|tool| tool == name),
            "unexpected {name}"
        );
    }
}

#[tokio::test]
async fn mcp_schema_retry_second_turn_keeps_only_the_rejected_tool_out() {
    let _guard = crate::storage::lock_test_env();
    for transport in [
        RejectionTransport::Preflight,
        RejectionTransport::StreamError,
        RejectionTransport::StreamEvent,
    ] {
        let (mut agent, provider) = fixture(transport, &[BAD], false).await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        agent
            .run_once_streaming_mpsc("first", vec![], None, tx.clone())
            .await
            .unwrap();
        agent
            .run_once_streaming_mpsc("second", vec![], None, tx)
            .await
            .unwrap();
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(
            events
                .iter()
                .filter(
                    |event| matches!(event, ServerEvent::TextDelta { text } if text == "completed")
                )
                .count(),
            2
        );
        let notices: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ServerEvent::SoftInterruptInjected {
                    content,
                    display_role,
                    ..
                } if content.contains(BAD) && display_role.as_deref() == Some("system") => {
                    Some(content)
                }
                _ => None,
            })
            .collect();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("rejected its function schema"));
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_tools(&requests[0], &[BAD, GOOD, "read"], &[]);
        for request in &requests[1..] {
            assert_tools(request, &[GOOD, "read"], &[BAD]);
            assert!(
                request
                    .messages
                    .iter()
                    .any(|message| message.content.iter().any(|block| {
                matches!(block, ContentBlock::Text { text, .. } if text.contains(notices[0].as_str()))
                    }))
            );
        }
    }
}

#[tokio::test]
async fn mcp_schema_retry_drops_two_tools_independently_in_blocking_turn() {
    let _guard = crate::storage::lock_test_env();
    let (mut agent, provider) =
        fixture(RejectionTransport::StreamEvent, &[BAD, OTHER_BAD], false).await;
    assert_eq!(agent.run_once_capture("test").await.unwrap(), "completed");
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_tools(&requests[0], &[BAD, OTHER_BAD, GOOD, "read"], &[]);
    assert_tools(&requests[1], &[OTHER_BAD, GOOD, "read"], &[BAD]);
    assert_tools(&requests[2], &[GOOD, "read"], &[BAD, OTHER_BAD]);
}

#[tokio::test]
async fn mcp_schema_retry_does_not_retry_a_built_in_or_unrelated_400() {
    let _guard = crate::storage::lock_test_env();
    for (bad, unrelated, expected) in [
        (&["read"][..], false, "function 'read'"),
        (&[][..], true, "invalid max_output_tokens"),
    ] {
        let (mut agent, provider) = fixture(RejectionTransport::Preflight, bad, unrelated).await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let error = agent
            .run_once_streaming_mpsc("test", vec![], None, tx)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains(expected), "{error:#}");
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_tools(&requests[0], &[BAD, GOOD, "read"], &[]);
    }
}

#[tokio::test]
async fn mcp_schema_retry_is_bounded_per_turn() {
    let _guard = crate::storage::lock_test_env();
    let bad = [BAD, OTHER_BAD, "mcp__test__third", "mcp__test__fourth"];
    let (mut agent, provider) = fixture(RejectionTransport::Preflight, &bad, false).await;
    let error = agent.run_once_capture("test").await.unwrap_err();
    assert!(format!("{error:#}").contains(bad[3]));
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    for (attempt, request) in requests.iter().enumerate() {
        assert_tools(request, &bad[attempt..], &bad[..attempt]);
    }
}

#[tokio::test]
async fn mcp_schema_retry_does_not_resend_a_rejected_frozen_additional_tool() {
    let _guard = crate::storage::lock_test_env();
    let (mut agent, provider) = fixture(RejectionTransport::StreamEvent, &[BAD], false).await;
    agent
        .tool_lock
        .set_mcp_mode(crate::config::McpToolsMode::Deferred);
    agent.add_message(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "call_fixture".into(),
            name: "mcp".into(),
            input: serde_json::json!({"action": "search", "query": "fixture"}),
            thought_signature: None,
        }],
    );
    let mut result = vec![ContentBlock::ToolResult {
        tool_use_id: "call_fixture".into(),
        content: "Found two tools.".into(),
        is_error: None,
    }];
    result.extend([BAD, GOOD].map(|name| ContentBlock::ToolReference {
        tool_use_id: "call_fixture".into(),
        tool_name: name.into(),
    }));
    let frozen = [BAD, GOOD].map(|name| {
        ToolDefinition::new(name, "Frozen tool", serde_json::json!({"type": "object"})).deferred()
    });
    crate::provider::openai_request::freeze_deferred_tools(&mut result, &frozen);
    agent.add_message(Role::User, result);

    assert_eq!(
        agent.run_once_capture("test replay").await.unwrap(),
        "completed"
    );
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_tools(&requests[0], &[BAD, GOOD, "read"], &[]);
    assert_tools(&requests[1], &[GOOD, "read"], &[BAD]);
}
