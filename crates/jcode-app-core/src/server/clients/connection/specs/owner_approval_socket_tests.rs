//! Owner approvals (premium workers, deeper nesting) reach the owner's local
//! Desktop panel exactly like the local TUI, and no other client.

use super::*;
use serde_json::json;

#[derive(Clone)]
struct IdleProvider;

#[async_trait]
impl Provider for IdleProvider {
    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        Ok(Box::pin(stream::iter(vec![Ok(StreamEvent::MessageEnd {
            stop_reason: Some("end_turn".into()),
        })])))
    }
    fn name(&self) -> &str {
        "owner-approval-socket"
    }
    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }
}

struct Client {
    reader: BufReader<crate::transport::ReadHalf>,
    writer: crate::transport::WriteHalf,
}

impl Client {
    async fn attach(socket: &std::path::Path, name: &str, session_id: &str, home: &Path) -> Self {
        let (reader, writer) = crate::transport::Stream::connect(socket)
            .await
            .unwrap()
            .into_split();
        let mut client = Self {
            reader: BufReader::new(reader),
            writer,
        };
        client
            .send(json!({
                "type": "subscribe",
                "id": 1,
                "target_session_id": session_id,
                "working_dir": home,
                "client_name": name,
            }))
            .await;
        client
            .until(|event| matches!(event, ServerEvent::Done { id: 1 }))
            .await;
        client
    }

    async fn send(&mut self, message: serde_json::Value) {
        self.writer
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn until(&mut self, matches: impl Fn(&ServerEvent) -> bool) -> ServerEvent {
        let mut seen = Vec::new();
        let found = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let mut line = String::new();
                assert_ne!(self.reader.read_line(&mut line).await.unwrap(), 0);
                let event = serde_json::from_str(&line).unwrap();
                if matches(&event) {
                    return event;
                }
                seen.push(line);
            }
        })
        .await;
        found.unwrap_or_else(|_| panic!("expected daemon event; received {seen:?}"))
    }

    async fn answer(&mut self, id: u64, request_id: &str, choice: &str) {
        self.send(json!({
            "type": "ask_user_response",
            "id": id,
            "request_id": request_id,
            "response": {"answers": [{"selected": [choice]}]},
        }))
        .await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_local_desktop_panel_answers_an_owner_approval_and_a_remote_one_cannot() {
    use crate::server::Server;

    let _lock = crate::storage::lock_test_env();
    let env = IsolatedReloadRecoveryEnv::new();
    let home = env._home.path();
    let session_id = "session_owl_owner_approval_desktop";
    let mut session = crate::session::Session::create_with_id(session_id.into(), None, None);
    session.add_message(
        crate::message::Role::User,
        vec![ContentBlock::Text {
            text: "Existing session.".into(),
            cache_control: None,
        }],
    );
    session.save().unwrap();
    let socket = env._runtime.path().join("owner.sock");
    let server = Server::new_with_paths(
        Arc::new(IdleProvider),
        socket.clone(),
        env._runtime.path().join("owner-debug.sock"),
    );
    let runtime = server.runtime();
    let daemon = runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&socket).unwrap());

    // Both arrive through a same-user Jcode bridge; only the transport differs.
    let mut remote = Client::attach(&socket, "jcode-desktop-remote/test", session_id, home).await;
    let mut desktop = Client::attach(&socket, "jcode-desktop-panel/test", session_id, home).await;

    // The depth approval card as the spawn path raises it.
    let approval = tokio::spawn(crate::tool::interactive::ask(
        crate::tool::interactive::AskRequest {
            requester: session_id.into(),
            call: "swarm-depth-socket".into(),
            questions: vec![crate::protocol::AskQuestion {
                question: "Allow deeper nesting?".into(),
                header: Some("Swarm depth".into()),
                options: ["Deny", "Allow for this session"]
                    .map(|label| crate::protocol::AskOption {
                        label: label.into(),
                        description: None,
                    })
                    .into(),
                multi_select: false,
                allow_other: false,
                approval: None,
            }],
            kind: crate::protocol::AskKind::PremiumSpawn,
            chain: Some(Vec::new()),
            direct: None,
            // Done is sent before the connection attaches its client.
            attach_wait: Some(Duration::from_secs(5)),
            parks_turn: false,
        },
    ));
    let ServerEvent::AskUserRequest {
        request_id, kind, ..
    } = desktop
        .until(|event| matches!(event, ServerEvent::AskUserRequest { .. }))
        .await
    else {
        unreachable!()
    };
    assert_eq!(kind, crate::protocol::AskKind::PremiumSpawn);

    remote
        .answer(7, &request_id, "Allow for this session")
        .await;
    // The card was never shown on the remote client, so its answer is refused.
    let refusal = remote
        .until(|event| matches!(event, ServerEvent::AskAnswerRejected { id: 7, .. }))
        .await;
    assert!(
        matches!(
            refusal,
            ServerEvent::AskAnswerRejected {
                reason: crate::protocol::AskAnswerRejection::NotPending,
                ..
            }
        ),
        "{refusal:?}"
    );
    assert!(
        !approval.is_finished(),
        "a refused answer must not resolve it"
    );

    desktop
        .answer(8, &request_id, "Allow for this session")
        .await;
    let response = tokio::time::timeout(Duration::from_secs(5), approval)
        .await
        .expect("the Desktop answer resolves the approval")
        .unwrap()
        .unwrap();
    let answers = response.answers.expect("an answer, not a decline");
    assert_eq!(answers[0].selected, ["Allow for this session"]);

    drop((remote, desktop));
    runtime.shutdown().await;
    daemon.await.unwrap();
}
