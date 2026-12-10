//! Real daemon socket: the skill judge proposes a skill after three user
//! turns, a dismissal clears it, and `skill_suggestion accept` runs the skill
//! without disturbing the pinned modes. Only the provider and the judge are
//! stubbed.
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

fn reply(skill: &str, state: Option<&str>) -> String {
    json!({"skill": skill, "reason": format!("{skill} fits"), "confidence": 0.9, "state": state})
        .to_string()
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

    async fn done(&mut self, id: u64) {
        self.until(|event| event["type"] == "done" && event["id"] == id)
            .await;
    }

    async fn turn(&mut self, id: u64, content: &str) {
        self.send(json!({"type": "message", "id": id, "content": content}))
            .await;
        self.done(id).await;
    }

    async fn suggestion(&mut self) -> Value {
        self.until(|event| event["type"] == "skill_advice").await["suggestion"].clone()
    }

    /// The next pushed snapshot that carries a suggestion.
    async fn next_suggestion(&mut self) -> Value {
        self.until(|event| event["type"] == "skill_advice" && !event["suggestion"].is_null())
            .await
    }

    /// Send a runtime command and return its result. A command that finds
    /// the session briefly busy (the judge counting a turn) is retried.
    async fn runtime(&mut self, id: u64, command: &str, args: Value) -> Value {
        for _ in 0..50 {
            self.send(
                json!({"type": "runtime_command", "id": id, "command": command, "args": args}),
            )
            .await;
            let reply = self
                .until(|event| {
                    matches!(
                        event["type"].as_str(),
                        Some("runtime_command_result" | "error")
                    ) && event["id"] == id
                })
                .await;
            if reply["type"] == "runtime_command_result" {
                return reply;
            }
            assert!(
                reply["message"].as_str().unwrap_or("").contains("busy"),
                "{reply}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("runtime command {command} stayed busy");
    }

    async fn accept(&mut self, id: u64, suggestion: &Value) -> Value {
        self.runtime(id, "skill_suggestion", json!(["accept", suggestion["id"]]))
            .await
    }
}

/// A daemon on an isolated home and socket, one attached client, and a
/// project holding `skills` as `(name, frontmatter extra, body)`.
struct Harness {
    client: Client,
    provider: RecordingProvider,
    judge: Arc<StubJudge>,
    handle: tokio::task::JoinHandle<()>,
    _project: tempfile::TempDir,
    _home: IsolatedReloadRecoveryEnv,
}

impl Harness {
    async fn start(skills: &[(&str, &str, &str)], replies: Vec<String>) -> Self {
        let home = IsolatedReloadRecoveryEnv::new();
        let project = tempfile::tempdir().unwrap();
        for (name, extra, body) in skills {
            let dir = project.path().join(".jcode/skills").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: Helps with {name}\n{extra}---\n{body}\n"),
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
        client.done(1).await;
        client.send(json!({"type": "get_history", "id": 2})).await;
        let history = client
            .until(|event| event["type"] == "history" && event["id"] == 2)
            .await;
        let session_id = history["session_id"].as_str().unwrap().to_owned();
        let judge = Arc::new(StubJudge {
            replies: std::sync::Mutex::new(replies.into()),
            prompts: Default::default(),
        });
        crate::agent::skill_advice::install_test_judge(&session_id, judge.clone());
        Self {
            client,
            provider,
            judge,
            handle,
            _project: project,
            _home: home,
        }
    }

    /// Requests sent after the first `skip`.
    fn requests_since(&self, skip: usize) -> Vec<String> {
        self.provider.requests.lock().unwrap()[skip..].to_vec()
    }

    fn request_count(&self) -> usize {
        self.provider.requests.lock().unwrap().len()
    }
}

#[tokio::test]
async fn judge_suggests_after_three_turns_then_dismiss_and_accept_follow_the_normal_paths() {
    let _lock = crate::storage::lock_test_env();
    let mut h = Harness::start(
        &[
            ("review-helper", "", "Review the change."),
            ("test-helper", "", "Write the missing tests."),
        ],
        vec![reply("review-helper", None), reply("test-helper", None)],
    )
    .await;

    h.client
        .turn(10, "Add a parser for the config format")
        .await;
    h.client.turn(11, "Handle the error cases too").await;
    assert!(
        h.judge.prompts.lock().unwrap().is_empty(),
        "no judge before three turns"
    );
    h.client.turn(12, "Looks good, what is next?").await;
    let first = h.client.suggestion().await;
    assert_eq!(first["skill"], "review-helper");
    assert_eq!(first["is_mode"], false);
    let prompt = h.judge.prompts.lock().unwrap()[0].clone();
    assert!(prompt.contains("User: Add a parser for the config format"));
    assert!(prompt.contains("- test-helper: Helps with test-helper"));

    // The suggestion never reaches the model.
    assert!(
        h.requests_since(0)
            .iter()
            .all(|text| !text.contains("review-helper fits"))
    );

    let dismissed = h
        .client
        .runtime(20, "skill_suggestion", json!(["dismiss", first["id"]]))
        .await;
    assert!(dismissed["data"]["suggestion"].is_null());
    assert_eq!(dismissed["data"]["changed"], true);
    assert!(h.client.suggestion().await.is_null(), "dismissal is pushed");

    for (id, text) in [
        (30, "Now the docs"),
        (31, "And the changelog"),
        (32, "Ship it"),
    ] {
        h.client.turn(id, text).await;
    }
    let second = h.client.suggestion().await;
    assert_eq!(second["skill"], "test-helper");
    let prompt = h.judge.prompts.lock().unwrap()[1].clone();
    assert!(prompt.contains("Dismissed skills: review-helper"));
    assert!(
        !prompt.contains("- review-helper:"),
        "dismissed skill is no candidate"
    );

    // Accept: the daemon runs the skill for this task and starts the turn.
    let before = h.request_count();
    let accepted = h.client.accept(40, &second).await;
    assert_eq!(accepted["data"]["changed"], true);
    assert_eq!(accepted["data"]["started"], true);
    assert_eq!(
        accepted["data"]["accepted"],
        json!({"skill": "test-helper", "is_mode": false})
    );
    assert_eq!(accepted["data"]["pinned_skills"], json!([]));
    assert!(accepted["data"]["suggestion"].is_null());
    assert!(accepted["data"].get("next_prompt").is_none(), "internal");
    h.client.done(40).await;
    // The attached client sees the user message of the turn the daemon
    // started, without a reload.
    let shown = h
        .client
        .until(|event| event["type"] == "peer_user_message")
        .await;
    assert_eq!(shown["content"], "Use /test-helper for the current task.");
    let ran = h.requests_since(before);
    assert_eq!(ran.len(), 1);
    assert_eq!(ran[0].matches("Write the missing tests.").count(), 1);
    assert!(ran[0].contains("Use /test-helper for the current task."));

    // The same id again is stale: nothing changes and no turn starts.
    let stale = h.client.accept(41, &second).await;
    assert_eq!(stale["data"]["changed"], false);
    assert!(stale["data"].get("started").is_none());

    h.handle.abort();
}

#[tokio::test]
async fn accepting_inside_a_pinned_mode_keeps_the_mode_and_its_state() {
    let _lock = crate::storage::lock_test_env();
    let mut h = Harness::start(
        &[
            (
                "flow-mode",
                "mode: true\nsuggests: review-helper, lint-mode\nstates:\n  - plan | Planning\n  - build | Building\n",
                "Follow the flow.",
            ),
            ("review-helper", "", "Review the change."),
            ("lint-mode", "", "Lint everything."),
        ],
        vec![
            reply("review-helper", Some("build")),
            reply("lint-mode", Some("build")),
        ],
    )
    .await;
    let pinned = h.client.runtime(5, "mode", json!(["flow-mode"])).await;
    assert_eq!(pinned["data"]["pinned_skills"], json!(["flow-mode"]));
    let flow_state = json!([{"mode": "flow-mode", "state": "build", "label": "Building",
        "source": "judge"}]);

    for id in 10..13 {
        h.client.turn(id, "Keep going").await;
    }
    let advice = h.client.next_suggestion().await;
    assert_eq!(advice["suggestion"]["skill"], "review-helper");
    assert_eq!(advice["mode_states"], flow_state);

    // A plain skill runs once for this task; the mode stays pinned.
    let before = h.request_count();
    let accepted = h.client.accept(20, &advice["suggestion"]).await;
    assert_eq!(accepted["data"]["changed"], true);
    assert_eq!(accepted["data"]["started"], true);
    assert_eq!(accepted["data"]["pinned_skills"], json!(["flow-mode"]));
    assert_eq!(accepted["data"]["mode_states"], flow_state);
    h.client.done(20).await;
    let shown = h
        .client
        .until(|event| event["type"] == "peer_user_message")
        .await;
    assert_eq!(shown["content"], "Use /review-helper for the current task.");
    h.client.turn(21, "And now?").await;
    let next_two = h.requests_since(before);
    assert_eq!(next_two.len(), 2);
    for request in &next_two {
        assert_eq!(
            request.matches("Review the change.").count(),
            1,
            "instructions reach the model once: {request}"
        );
        assert!(request.contains("The active session modes (flow-mode) stay in force."));
    }
    let mode = h.client.runtime(22, "mode", json!([])).await;
    assert_eq!(mode["data"]["pinned_skills"], json!(["flow-mode"]));
    let skills = h.client.runtime(23, "skills", json!([])).await;
    assert_eq!(skills["data"]["pinned_skills"], json!(["flow-mode"]));
    assert_eq!(skills["data"]["skill_advice"]["mode_states"], flow_state);

    // A mode joins the pinned set after the modes already pinned.
    h.client.turn(24, "One more").await;
    let advice = h.client.next_suggestion().await;
    assert_eq!(advice["suggestion"]["skill"], "lint-mode");
    assert_eq!(advice["suggestion"]["is_mode"], true);
    let prompt = h.judge.prompts.lock().unwrap()[1].clone();
    assert!(
        !prompt.contains("- review-helper:"),
        "an accepted skill is never offered again"
    );
    let before = h.request_count();
    let accepted = h.client.accept(30, &advice["suggestion"]).await;
    assert_eq!(
        accepted["data"]["pinned_skills"],
        json!(["flow-mode", "lint-mode"])
    );
    assert_eq!(
        accepted["data"]["accepted"],
        json!({"skill": "lint-mode", "is_mode": true})
    );
    assert_eq!(accepted["data"]["mode_states"], flow_state);
    h.client.done(30).await;
    let ran = h.requests_since(before);
    assert!(ran[0].contains("Lint everything."), "mode announced");
    assert!(ran[0].contains("Follow the flow."), "earlier mode kept");

    h.handle.abort();
}
