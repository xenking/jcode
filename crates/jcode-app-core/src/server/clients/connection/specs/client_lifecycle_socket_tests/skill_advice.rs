//! Real daemon socket: the skill judge proposes a skill after three user
//! turns, a dismissal clears it, and accepting runs the skill through the
//! same `mode --invoke-skill` path a typed `/<skill>` takes. Only the
//! provider and the judge are stubbed.
use super::*;
use crate::server::Server;
use serde_json::{Value, json};
use std::collections::VecDeque;

/// Answers every turn and records each request's text.
#[derive(Clone, Default)]
struct RecordingProvider {
    requests: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl Provider for RecordingProvider {
    async fn complete(
        &self,
        messages: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        let text = messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.requests.lock().unwrap().push(text);
        Ok(Box::pin(stream::iter(vec![
            Ok(StreamEvent::TextDelta("Done.".into())),
            Ok(StreamEvent::MessageEnd {
                stop_reason: Some("end_turn".into()),
            }),
        ])))
    }
    fn name(&self) -> &str {
        "skill-advice"
    }
    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

/// Scripted judge: replies in order and records each prompt.
struct StubJudge {
    replies: std::sync::Mutex<VecDeque<String>>,
    prompts: std::sync::Mutex<Vec<String>>,
}

#[async_trait]
impl crate::agent::skill_advice::SkillJudge for StubJudge {
    async fn complete(&self, _system: &str, user: &str) -> Result<String> {
        self.prompts.lock().unwrap().push(user.to_owned());
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("judge script exhausted"))
    }
}

struct Client {
    reader: BufReader<crate::transport::ReadHalf>,
    writer: crate::transport::WriteHalf,
    /// Events read while waiting for another one, oldest first.
    backlog: VecDeque<Value>,
}

impl Client {
    async fn send(&mut self, request: Value) {
        self.writer
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
    }

    /// Oldest unconsumed event (unwrapped from its turn scope) matching
    /// `pred`. Pushed events and replies may arrive in either order.
    async fn until(&mut self, pred: impl Fn(&Value) -> bool) -> Value {
        if let Some(index) = self.backlog.iter().position(&pred) {
            return self.backlog.remove(index).unwrap();
        }
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let mut line = String::new();
                assert!(self.reader.read_line(&mut line).await.unwrap() > 0);
                let mut event: Value = serde_json::from_str(&line).unwrap();
                if event["type"] == "turn_event" {
                    event = event["event"].take();
                }
                if pred(&event) {
                    return event;
                }
                self.backlog.push_back(event);
            }
        })
        .await
        .expect("expected event")
    }

    async fn turn(&mut self, id: u64, content: &str) {
        self.send(json!({"type": "message", "id": id, "content": content}))
            .await;
        self.until(|event| event["type"] == "done" && event["id"] == id)
            .await;
    }

    async fn suggestion(&mut self) -> Value {
        self.until(|event| event["type"] == "skill_advice").await["suggestion"].clone()
    }
}

#[tokio::test]
async fn judge_suggests_after_three_turns_then_dismiss_and_accept_follow_the_normal_paths() {
    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let project = tempfile::tempdir().unwrap();
    for (name, body) in [
        ("review-helper", "Review the change."),
        ("test-helper", "Write the missing tests."),
    ] {
        let dir = project.path().join(".jcode/skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Helps with {name}\n---\n{body}\n"),
        )
        .unwrap();
    }
    let provider = RecordingProvider::default();
    let socket = home._runtime.path().join("advice.sock");
    let server = Server::new_with_paths(
        Arc::new(provider.clone()),
        socket.clone(),
        home._runtime.path().join("advice-debug.sock"),
    );
    let handle = server
        .runtime()
        .spawn_main_accept_loop(crate::transport::Listener::bind(&socket).unwrap());
    let (reader, writer) = crate::transport::Stream::connect(&socket)
        .await
        .unwrap()
        .into_split();
    let mut client = Client {
        reader: BufReader::new(reader),
        writer,
        backlog: VecDeque::new(),
    };
    client
        .send(json!({"type": "subscribe", "id": 1, "working_dir": project.path()}))
        .await;
    client
        .until(|event| event["type"] == "done" && event["id"] == 1)
        .await;
    client.send(json!({"type": "get_history", "id": 2})).await;
    let history = client
        .until(|event| event["type"] == "history" && event["id"] == 2)
        .await;
    let session_id = history["session_id"].as_str().unwrap().to_owned();

    let reply = |skill: &str| {
        json!({"skill": skill, "reason": format!("{skill} fits"), "confidence": 0.9, "state": null})
            .to_string()
    };
    let judge = Arc::new(StubJudge {
        replies: std::sync::Mutex::new(VecDeque::from([
            reply("review-helper"),
            reply("test-helper"),
        ])),
        prompts: Default::default(),
    });
    crate::agent::skill_advice::install_test_judge(&session_id, judge.clone());

    client.turn(10, "Add a parser for the config format").await;
    client.turn(11, "Handle the error cases too").await;
    assert!(
        judge.prompts.lock().unwrap().is_empty(),
        "no judge before three turns"
    );
    client.turn(12, "Looks good, what is next?").await;
    let first = client.suggestion().await;
    assert_eq!(first["skill"], "review-helper");
    assert_eq!(first["is_mode"], false);
    let prompt = judge.prompts.lock().unwrap()[0].clone();
    assert!(prompt.contains("User: Add a parser for the config format"));
    assert!(prompt.contains("- test-helper: Helps with test-helper"));

    // The suggestion never reaches the model.
    let requests = provider.requests.lock().unwrap().clone();
    assert!(
        requests
            .iter()
            .all(|text| !text.contains("review-helper fits"))
    );

    client
        .send(
            json!({"type": "runtime_command", "id": 20, "command": "skill_suggestion",
            "args": ["dismiss", first["id"]]}),
        )
        .await;
    let dismissed = client
        .until(|event| event["type"] == "runtime_command_result" && event["id"] == 20)
        .await;
    assert!(dismissed["data"]["suggestion"].is_null());
    assert_eq!(dismissed["data"]["changed"], true);
    assert!(client.suggestion().await.is_null(), "dismissal is pushed");

    for (id, text) in [
        (30, "Now the docs"),
        (31, "And the changelog"),
        (32, "Ship it"),
    ] {
        client.turn(id, text).await;
    }
    let second = client.suggestion().await;
    assert_eq!(second["skill"], "test-helper");
    let prompt = judge.prompts.lock().unwrap()[1].clone();
    assert!(prompt.contains("Dismissed skills: review-helper"));
    assert!(
        !prompt.contains("- review-helper:"),
        "dismissed skill is no candidate"
    );

    // Accept: exactly what a typed `/test-helper` sends.
    client
        .send(
            json!({"type": "runtime_command", "id": 40, "command": "mode",
            "args": ["--invoke-skill", "test-helper", ""]}),
        )
        .await;
    let pinned = client
        .until(|event| event["type"] == "runtime_command_result" && event["id"] == 40)
        .await;
    assert_eq!(pinned["data"]["pinned_skills"], json!(["test-helper"]));
    assert!(client.suggestion().await.is_null(), "accepting resolves it");
    client.turn(41, "Go").await;
    let last = provider.requests.lock().unwrap().last().cloned().unwrap();
    assert!(
        last.contains("Write the missing tests."),
        "skill ran: {last}"
    );

    handle.abort();
}
