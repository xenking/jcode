use super::*;
use crate::network_retry::test_hooks::{TestNetworkHooks, with_test_network_hooks};
use crate::tool::Tool;
use std::sync::Mutex;

#[derive(Clone, Copy)]
enum Reaction {
    Summarize,
    Ignore,
    Abort,
    LoseClosingRequestOnce,
    SecondCallQueued,
}

#[derive(Clone)]
struct FinishFixture {
    dialect: Dialect,
    reaction: Reaction,
    calls: Arc<Mutex<Vec<CapturedRequest>>>,
}

struct CapturedRequest {
    wire: Value,
    prompt_suffix: String,
    tools_forbidden: bool,
}

#[async_trait]
impl Provider for FinishFixture {
    async fn complete_split(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        system: &str,
        dynamic: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        let mut calls = self.calls.lock().unwrap();
        let sequence = calls.len();
        let stable_end = messages
            .iter()
            .position(Message::is_request_only)
            .unwrap_or(messages.len());
        calls.push(CapturedRequest {
            wire: wire_request(self.dialect, &messages[..stable_end], tools, system, ""),
            prompt_suffix: wire_request(self.dialect, messages, tools, system, dynamic).to_string(),
            tools_forbidden: jcode_provider_core::tools_forbidden(),
        });
        if sequence == 1 && matches!(self.reaction, Reaction::LoseClosingRequestOnce) {
            return Ok(Box::pin(futures::stream::iter([Ok(StreamEvent::Error {
                message: "client error (SendRequest): http2 error: stream error received".into(),
                retry_after_secs: None,
            })])));
        }
        let events = if sequence == 0 || matches!(self.reaction, Reaction::Ignore) {
            let mut ids = vec![format!("finish-fixture-{sequence}")];
            if matches!(self.reaction, Reaction::SecondCallQueued) {
                ids.push(format!("finish-fixture-{sequence}-queued"));
            }
            let mut events = Vec::new();
            for id in ids {
                events.extend([
                    StreamEvent::ToolUseStart {
                        id: id.clone(),
                        name: "finish-fixture".into(),
                    },
                    StreamEvent::ToolInputDeltaFor {
                        id: id.clone(),
                        delta: "{\"fixture\":true}".into(),
                    },
                    StreamEvent::ToolUseEndFor { id },
                ]);
            }
            events.push(StreamEvent::MessageEnd {
                stop_reason: Some("tool_use".into()),
            });
            events
        } else {
            vec![
                StreamEvent::TextDelta("Completed the fixture. Nothing left.".into()),
                StreamEvent::MessageEnd {
                    stop_reason: Some("end_turn".into()),
                },
            ]
        };
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }

    async fn complete(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        system: &str,
        resume: Option<&str>,
    ) -> Result<EventStream> {
        self.complete_split(messages, tools, system, "", resume)
            .await
    }

    fn name(&self) -> &str {
        self.dialect.name()
    }
    fn model(&self) -> String {
        self.dialect.model()
    }
    fn supports_tool_choice_none(&self) -> bool {
        true
    }
    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

struct FinishFixtureTool {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl crate::tool::Tool for FinishFixtureTool {
    fn name(&self) -> &str {
        "finish-fixture"
    }
    fn description(&self) -> &str {
        "Wait for a stop request during execution."
    }
    fn parameters_schema(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(
        &self,
        _: Value,
        _: crate::tool::ToolContext,
    ) -> Result<crate::tool::ToolOutput> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(crate::tool::ToolOutput::new("original tool completed"))
    }
}

async fn run(
    dialect: Dialect,
    reaction: Reaction,
) -> (Vec<CapturedRequest>, Vec<crate::session::StoredMessage>) {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(FinishFixture {
        dialect,
        reaction,
        calls: calls.clone(),
    });
    let registry = Registry::empty();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let tool = Arc::new(FinishFixtureTool {
        started: started.clone(),
        release: release.clone(),
    });
    registry.register(tool.name().into(), tool).await;
    let mut agent = Agent::new(provider, registry);
    agent.session.set_debug(false);
    let id = agent.session_id().to_owned();
    let signal = agent.graceful_shutdown_signal();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let turn = agent.run_once_streaming_mpsc("Run the fixture", vec![], None, tx);
    let stop = async {
        started.notified().await;
        if matches!(reaction, Reaction::Abort) {
            crate::turn_cancel_registry::mark_interruption(
                &id,
                crate::turn_cancel_registry::TurnInterruptionReason::Cancel,
            );
            signal.fire();
            return;
        }
        assert!(crate::turn_cancel_registry::request_finish(
            &id,
            "fixture requested finish"
        ));
        assert!(
            !signal.is_set(),
            "FinishNow must not cancel the in-flight tool"
        );
        release.notify_one();
    };
    with_test_network_hooks(
        TestNetworkHooks::from_probe_sequence(vec![false, true]),
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(turn, stop) }),
    )
    .await
    .expect("fixture tool did not reach its safe boundary")
    .0
    .unwrap();
    let stored = agent.session.cloned_messages();
    (
        Arc::try_unwrap(calls)
            .map(|v| v.into_inner().unwrap())
            .unwrap_or_else(|v| std::mem::take(&mut *v.lock().unwrap())),
        stored,
    )
}

fn results(history: &[crate::session::StoredMessage]) -> Vec<(&str, &str, bool)> {
    history
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => Some((
                tool_use_id.as_str(),
                content.as_str(),
                *is_error == Some(true),
            )),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn finish_now_preserves_anthropic_and_responses_cache_prefixes() {
    for dialect in [Dialect::Anthropic, Dialect::Responses] {
        let (calls, history) = run(dialect, Reaction::Summarize).await;
        assert_eq!(calls.len(), 2);
        let [first, summary] = calls.as_slice() else {
            unreachable!()
        };
        assert!(!first.tools_forbidden && !summary.tools_forbidden);
        assert_eq!(first.wire["tools"], summary.wire["tools"]);
        assert_eq!(first.wire["system"], summary.wire["system"]);
        assert!(
            summary.wire["items"]
                .as_array()
                .unwrap()
                .starts_with(first.wire["items"].as_array().unwrap())
        );
        assert!(!summary.wire.to_string().contains("Finish the current turn"));
        assert!(
            summary
                .prompt_suffix
                .contains("Finish the current turn now (fixture requested finish)")
        );
        assert!(summary.prompt_suffix.contains("original tool completed"));
        assert_eq!(
            results(&history),
            [("finish-fixture-0", "original tool completed", false)]
        );
        assert!(
            history
                .last()
                .unwrap()
                .content
                .iter()
                .any(|block| matches!(block,
            ContentBlock::Text { text, .. } if text == "Completed the fixture. Nothing left."))
        );
    }
}

#[tokio::test]
async fn finish_now_refuses_each_ignored_tool_and_caps_requests() {
    let (calls, history) = run(Dialect::Responses, Reaction::Ignore).await;
    assert_eq!(calls.len(), 3);
    assert!(!calls[1].tools_forbidden);
    assert!(calls[2].tools_forbidden);
    assert_eq!(calls[1].wire["tools"], calls[2].wire["tools"]);
    assert!(
        calls[2]
            .prompt_suffix
            .contains("Tool not run: the turn is finishing")
    );
    let results = results(&history);
    assert_eq!(results.len(), 3);
    assert_eq!(
        results[0],
        ("finish-fixture-0", "original tool completed", false)
    );
    assert!(results[1].2 && results[2].2);
    assert_eq!(results[1].0, "finish-fixture-1");
    assert_eq!(results[2].0, "finish-fixture-2");
}

#[tokio::test]
async fn abort_still_interrupts_the_active_tool_without_a_summary_request() {
    let (calls, history) = run(Dialect::Responses, Reaction::Abort).await;
    assert_eq!(calls.len(), 1);
    assert!(
        results(&history)
            .iter()
            .all(|(_, text, _)| *text != "original tool completed")
    );
}

#[tokio::test]
async fn finish_now_still_summarizes_after_the_closing_request_is_lost() {
    let (calls, history) = run(Dialect::Responses, Reaction::LoseClosingRequestOnce).await;
    assert_eq!(calls.len(), 3, "the lost closing request must be retried");
    assert!(
        calls[2]
            .prompt_suffix
            .contains("Finish the current turn now")
    );
    assert!(!calls[2].tools_forbidden);
    let summary = history
        .iter()
        .flat_map(|m| m.content.iter())
        .any(|block| matches!(block, ContentBlock::Text { text, .. } if text.contains("Completed the fixture")));
    assert!(summary, "the turn ended without the requested summary");
}

#[tokio::test]
async fn finish_now_refuses_calls_queued_behind_the_running_tool() {
    let (calls, history) = run(Dialect::Responses, Reaction::SecondCallQueued).await;
    assert_eq!(calls.len(), 2);
    assert_eq!(
        results(&history),
        vec![
            ("finish-fixture-0", "original tool completed", false),
            (
                "finish-fixture-0-queued",
                "Tool not run: the turn is finishing. Summarize the completed work and what remains.",
                true
            ),
        ]
    );
}
