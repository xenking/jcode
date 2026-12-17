//! A turn that answers with a lone `user_response` ends there: the Markdown
//! reaches the user once, the model sees a short acknowledgement, and the next
//! user turn extends the cached prefix.
use super::*;
use std::sync::Mutex;

const MARKDOWN: &str = "# Plan\n\n- **one** answer, shown once";
const RESTATED: &str = "Restated answer.";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Answer {
    /// One successful `user_response` and nothing else.
    Lone,
    /// `user_response` plus another tool call in the same message.
    Mixed,
    /// A `user_response` call that fails validation.
    Invalid,
}

#[derive(Clone)]
struct AnswerFixture {
    dialect: Dialect,
    answer: Answer,
    calls: Arc<Mutex<Vec<Value>>>,
}

fn tool_call(id: &str, name: &str, input: Value) -> [StreamEvent; 3] {
    [
        StreamEvent::ToolUseStart {
            id: id.into(),
            name: name.into(),
        },
        StreamEvent::ToolInputDeltaFor {
            id: id.into(),
            delta: input.to_string(),
        },
        StreamEvent::ToolUseEndFor { id: id.into() },
    ]
}

#[async_trait]
impl Provider for AnswerFixture {
    async fn complete_split(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        system: &str,
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        let mut calls = self.calls.lock().unwrap();
        let stable_end = messages
            .iter()
            .position(Message::is_request_only)
            .unwrap_or(messages.len());
        calls.push(wire_request(
            self.dialect,
            &messages[..stable_end],
            tools,
            system,
            "",
        ));
        let events: Vec<StreamEvent> = if calls.len() == 1 {
            let content = match self.answer {
                Answer::Invalid => json!(42),
                Answer::Lone | Answer::Mixed => json!(MARKDOWN),
            };
            let mut events = tool_call(
                "answer-0",
                "user_response",
                json!({"content": content, "title": "Plan", "intent": "Answer"}),
            )
            .to_vec();
            if self.answer == Answer::Mixed {
                events.extend(tool_call("echo-0", "answer-echo", json!({})));
            }
            events.push(StreamEvent::MessageEnd {
                stop_reason: Some("tool_use".into()),
            });
            events
        } else {
            vec![
                StreamEvent::TextDelta(RESTATED.into()),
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
    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

struct EchoTool;

#[async_trait]
impl crate::tool::Tool for EchoTool {
    fn name(&self) -> &str {
        "answer-echo"
    }
    fn description(&self) -> &str {
        "Echo."
    }
    fn parameters_schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn execute(
        &self,
        _: Value,
        _: crate::tool::ToolContext,
    ) -> Result<crate::tool::ToolOutput> {
        Ok(crate::tool::ToolOutput::new("echoed"))
    }
}

struct Run {
    calls: Arc<Mutex<Vec<Value>>>,
    agent: Agent,
    captured: Option<String>,
    _desktop: Option<Box<dyn std::any::Any>>,
}

impl Run {
    fn calls(&self) -> Vec<Value> {
        self.calls.lock().unwrap().clone()
    }
}

async fn run(dialect: Dialect, answer: Answer, desktop: bool, streaming: bool) -> Run {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(AnswerFixture {
        dialect,
        answer,
        calls: calls.clone(),
    });
    let registry = Registry::new(provider.clone()).await;
    registry
        .register("answer-echo".into(), Arc::new(EchoTool))
        .await;
    let mut agent = Agent::new(provider, registry);
    agent.session.set_debug(false);
    let desktop = desktop.then(|| {
        Box::new(crate::tool::interactive::attach_desktop(agent.session_id()))
            as Box<dyn std::any::Any>
    });
    let captured = if streaming {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::time::timeout(
            Duration::from_secs(10),
            agent.run_once_streaming_mpsc("Answer the question", vec![], None, tx),
        )
        .await
        .unwrap()
        .unwrap();
        None
    } else {
        Some(
            tokio::time::timeout(
                Duration::from_secs(10),
                agent.run_once_capture("Answer the question"),
            )
            .await
            .unwrap()
            .unwrap(),
        )
    };
    Run {
        calls,
        agent,
        captured,
        _desktop: desktop,
    }
}

fn tool_results(history: &[crate::session::StoredMessage]) -> Vec<String> {
    history
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn lone_user_response_ends_the_turn_without_restating_it() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    for streaming in [true, false] {
        let run = run(Dialect::Anthropic, Answer::Lone, true, streaming).await;
        assert_eq!(
            run.calls().len(),
            1,
            "streaming={streaming}: no second request"
        );
        let history = run.agent.session.cloned_messages();
        let results = tool_results(&history);
        assert_eq!(results.len(), 1, "{results:?}");
        assert!(
            !results[0].is_empty() && !results[0].contains("**one** answer"),
            "the model sees a short acknowledgement, not the Markdown: {results:?}"
        );
        assert!(
            history
                .iter()
                .all(|message| !message.content.iter().any(
                    |block| matches!(block, ContentBlock::Text { text, .. } if text == RESTATED)
                )),
            "streaming={streaming}"
        );
        // `jcode run` prints the answer, and every final-text consumer reads it.
        if let Some(captured) = &run.captured {
            assert_eq!(captured, MARKDOWN);
        }
        assert_eq!(
            run.agent.final_assistant_text_after(0).as_deref(),
            Some(MARKDOWN)
        );
        assert_eq!(run.agent.last_assistant_text().as_deref(), Some(MARKDOWN));
    }
}

/// A worker that answers with `user_response` reports that answer to its
/// coordinator instead of "No report captured".
#[tokio::test]
async fn worker_report_carries_the_user_response_answer() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let run = run(Dialect::Anthropic, Answer::Lone, true, true).await;
    let report = run.agent.recent_assistant_output_tail_after(0);
    let message = jcode_swarm_core::completion_notification_with_lane_plan(
        "worker",
        "ready",
        report.as_deref(),
        None,
    );
    assert!(
        message.ends_with(&format!("Final response:\n{MARKDOWN}")),
        "{message}"
    );
}

/// After an ended turn the history ends on a tool result. The next user turn
/// must still build a valid request whose earlier prefix is unchanged.
#[tokio::test]
async fn follow_up_after_an_answered_turn_extends_the_prefix() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    for dialect in [Dialect::Anthropic, Dialect::Responses] {
        let mut run = run(dialect, Answer::Lone, true, true).await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        run.agent
            .run_once_streaming_mpsc("Thanks. One more thing?", vec![], None, tx)
            .await
            .unwrap();
        let calls = run.calls();
        assert_eq!(calls.len(), 2, "{dialect:?}");
        let (first, second) = (&calls[0], &calls[1]);
        assert_eq!(first["tools"], second["tools"]);
        assert_eq!(first["system"], second["system"]);
        let first_items = first["items"].as_array().unwrap();
        let items = second["items"].as_array().unwrap();
        assert!(
            items.starts_with(first_items),
            "{dialect:?}: the earlier prefix must stay byte-identical"
        );
        let tail = &items[first_items.len()..];
        let tail_text = Value::Array(tail.to_vec()).to_string();
        match dialect {
            Dialect::Anthropic | Dialect::Fable => {
                let [call, results @ ..] = tail else {
                    panic!("{tail_text}")
                };
                assert_eq!(call["role"], "assistant", "{tail_text}");
                let tool_use = call["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|block| block["type"] == "tool_use")
                    .expect("tool_use");
                let user = results.iter().all(|item| item["role"] == "user");
                assert!(user, "{tail_text}");
                let blocks: Vec<&Value> = results
                    .iter()
                    .flat_map(|item| item["content"].as_array().unwrap())
                    .collect();
                assert_eq!(blocks[0]["type"], "tool_result", "{tail_text}");
                assert_eq!(blocks[0]["tool_use_id"], tool_use["id"]);
                assert!(
                    !blocks[0].to_string().contains("**one** answer"),
                    "{tail_text}"
                );
                assert!(
                    blocks
                        .last()
                        .unwrap()
                        .to_string()
                        .contains("One more thing?"),
                    "{tail_text}"
                );
            }
            Dialect::Responses => {
                let kinds: Vec<&str> = tail
                    .iter()
                    .map(|item| item["type"].as_str().unwrap_or("message"))
                    .collect();
                let call = kinds.iter().position(|kind| *kind == "function_call");
                let output = kinds
                    .iter()
                    .position(|kind| *kind == "function_call_output");
                let (Some(call), Some(output)) = (call, output) else {
                    panic!("{tail_text}")
                };
                assert_eq!(output, call + 1, "{tail_text}");
                assert_eq!(tail[call]["call_id"], tail[output]["call_id"]);
                assert!(
                    !tail[output].to_string().contains("**one** answer"),
                    "{tail_text}"
                );
                let last = tail.last().unwrap();
                assert_eq!(last["role"], "user", "{tail_text}");
                assert!(last.to_string().contains("One more thing?"), "{tail_text}");
            }
        }
    }
}

/// Mixed calls, a failed call and a disconnected Desktop keep today's loop:
/// the model gets another request.
#[tokio::test]
async fn other_user_response_rounds_keep_the_loop() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    for (answer, desktop) in [
        (Answer::Mixed, true),
        (Answer::Invalid, true),
        (Answer::Lone, false),
    ] {
        for streaming in [true, false] {
            let run = run(Dialect::Anthropic, answer, desktop, streaming).await;
            assert_eq!(
                run.calls().len(),
                2,
                "{answer:?} desktop={desktop} streaming={streaming}"
            );
            assert_eq!(
                run.agent.final_assistant_text_after(0).as_deref(),
                Some(RESTATED)
            );
        }
    }
}
