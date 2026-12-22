//! DeepSeek through Hugging Face and OpenRouter: implicit prefix caches reuse
//! only an exact earlier request. After compaction with a todo plan, each tool
//! round must append to the previous request, both in the KV monitor's
//! durable signature and in the chat wire JSON.

use super::*;
use crate::tool::{Tool, ToolContext};
use serde_json::{Value, json};
use std::sync::Mutex;

const MODEL: &str = "deepseek-ai/DeepSeek-V4.1-Flash-1214";
const TOOL: &str = "fixture_shell";
const ROUNDS: usize = 4;

fn save_plan(session_id: &str, status: &str) {
    crate::todo::save_todos(
        session_id,
        &[crate::todo::TodoItem {
            id: "stand".into(),
            content: "Build local BO stand".into(),
            status: status.into(),
            ..Default::default()
        }],
    )
    .unwrap();
}

struct FixtureShell;

#[async_trait]
impl Tool for FixtureShell {
    fn name(&self) -> &str {
        TOOL
    }
    fn description(&self) -> &str {
        "Return fixed shell output."
    }
    fn parameters_schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn execute(&self, input: Value, context: ToolContext) -> Result<ToolOutput> {
        if input["round"] == 2 {
            save_plan(&context.session_id, "completed");
        }
        Ok(ToolOutput::new(format!("output {}", input["round"])))
    }
}

#[derive(Clone, Default)]
struct ToolRounds {
    requests: Arc<Mutex<Vec<Vec<Message>>>>,
}

#[async_trait]
impl Provider for ToolRounds {
    async fn complete(
        &self,
        messages: &[Message],
        _tools: &[ToolDefinition],
        _system: &str,
        _resume_session_id: Option<&str>,
    ) -> Result<EventStream> {
        let round = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(messages.to_vec());
            requests.len() - 1
        };
        let events = if round < ROUNDS {
            let id = format!("call_{round}");
            vec![
                StreamEvent::ThinkingDelta(format!("Round {round}: inspect the stand.")),
                StreamEvent::ToolUseStart {
                    id: id.clone(),
                    name: TOOL.into(),
                },
                StreamEvent::ToolInputDeltaFor {
                    id: id.clone(),
                    delta: json!({"round": round}).to_string(),
                },
                StreamEvent::ToolUseEndFor { id },
                StreamEvent::MessageEnd {
                    stop_reason: Some("tool_calls".into()),
                },
            ]
        } else {
            vec![
                StreamEvent::TextDelta("Done.".into()),
                StreamEvent::MessageEnd {
                    stop_reason: Some("stop".into()),
                },
            ]
        };
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }

    fn name(&self) -> &str {
        "OpenRouter"
    }

    fn model(&self) -> String {
        MODEL.into()
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

fn first_difference<T: PartialEq>(before: &[T], after: &[T]) -> Option<usize> {
    before
        .iter()
        .zip(after)
        .position(|(old, new)| old != new)
        .or((after.len() < before.len()).then_some(after.len()))
}

#[tokio::test]
async fn deepseek_tool_rounds_after_compaction_extend_the_previous_request() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let mut session = crate::session::Session::create(None, None);
    session.add_message(Role::User, Message::user("Earlier request").content);
    save_plan(session.id(), "in_progress");
    session.adopt_compaction(Some(crate::session::StoredCompactionState {
        summary_text: "Earlier conversation".into(),
        plan_context: Some(crate::compaction::format_compaction_plan(session.id()).unwrap()),
        openai_encrypted_content: None,
        snapcompact: None,
        covers_up_to_turn: 1,
        original_turn_count: 1,
        compacted_count: session.message_count(),
    }));
    let provider = ToolRounds::default();
    let registry = Registry::empty();
    registry.register(TOOL.into(), Arc::new(FixtureShell)).await;
    let mut agent = Agent::new_with_session(Arc::new(provider.clone()), registry, session, None);

    let (tx, mut rx) = tokio_mpsc::unbounded_channel();
    agent
        .run_once_streaming_mpsc("Build the replay stand", vec![], None, tx)
        .await
        .unwrap();

    let mut signatures = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let crate::protocol::ServerEvent::KvCacheRequest { message_hashes, .. } = event {
            signatures.push(message_hashes);
        }
    }
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), ROUNDS + 1);
    assert_eq!(signatures.len(), requests.len());
    let wire: Vec<Vec<Value>> = requests
        .iter()
        .map(|messages| {
            jcode_provider_openrouter::request::build_chat_messages(
                messages, "system", true, false, false,
            )
        })
        .collect();
    for round in 1..requests.len() {
        if let Some(index) = first_difference(&signatures[round - 1], &signatures[round]) {
            panic!("request {round}: durable message #{index} changed");
        }
        if let Some(index) = first_difference(&wire[round - 1], &wire[round]) {
            panic!(
                "request {round}: wire item {index} changed\nbefore {}\nafter  {}",
                wire[round - 1]
                    .get(index)
                    .map_or_else(String::new, Value::to_string),
                wire[round]
                    .get(index)
                    .map_or_else(String::new, Value::to_string),
            );
        }
        assert!(wire[round].len() > wire[round - 1].len());
    }
    let last = wire.last().unwrap().to_owned();
    assert!(
        last.iter().any(|item| item["reasoning_content"]
            .as_str()
            .is_some_and(|text| text.contains("Round 0"))),
        "replayed reasoning missing: {}",
        Value::Array(last.clone())
    );
    assert!(
        last.iter().any(|item| item["content"]
            .as_str()
            .is_some_and(|text| text.contains("Todo plan changes"))),
        "the completed todo must reach the model as an appended delta"
    );
}
