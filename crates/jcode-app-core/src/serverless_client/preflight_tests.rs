use super::receipt_tests::accept_worker;
use super::*;
use crate::auth::test_sandbox::AuthTestSandbox;
use crate::provider::EventStream;
use tokio::time::{advance, pause, resume, timeout};

struct Preflight {
    listener: TcpListener,
    events: EventStream,
    client_env: String,
    // Recovery must rotate even a worker whose socket still appears healthy.
    _worker: BufReader<TcpStream>,
    _home: AuthTestSandbox,
}

impl Preflight {
    async fn start(session: &str, messages: &[Message]) -> Self {
        let home = AuthTestSandbox::new().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = ServerlessGatewayProvider {
            inference: None,
            gateway_url: format!("http://{}", listener.local_addr().unwrap()),
            grant: "grant".into(),
            grant_lifecycle: None,
            selection: std::sync::Mutex::new(exact_route::Selection::new("anthropic".into())),
            serving: Default::default(),
            interrupts: Default::default(),
            execution: exec_worker::ExecutionWorker::new(home.root().to_owned()),
        };
        provider.set_session_id(session);
        let client_env = provider.execution.client_env.to_string();
        let (worker, events) = tokio::join!(
            accept_worker(&listener, session, &client_env),
            provider.complete(messages, &[], "test system", None)
        );
        Self {
            listener,
            events: events.unwrap(),
            client_env,
            _worker: worker,
            _home: home,
        }
    }

    async fn health(&self) -> BufReader<TcpStream> {
        let (socket, headers) = next_request(&self.listener).await;
        assert!(!headers.to_ascii_lowercase().contains("authorization:"));
        assert!(
            headers.starts_with("GET /health "),
            "{:?}",
            headers.lines().next()
        );
        socket
    }

    async fn recover_health(&mut self, seconds: u64) {
        let mut healthy = self.retry_health(seconds).await;
        reply(
            &mut healthy,
            "application/json",
            r#"{"capabilities":["turn_context.v1","turns.cancel.v1"]}"#,
        )
        .await;
    }

    async fn expect_retry(&mut self) {
        assert!(matches!(
            self.events.next().await.unwrap().unwrap(),
            StreamEvent::ConnectionPhase { .. }
        ));
        assert!(matches!(self.events.next().await.unwrap().unwrap(),
            StreamEvent::StatusDetail { detail } if !detail.trim().is_empty()));
    }

    async fn retry_health(&mut self, seconds: u64) -> BufReader<TcpStream> {
        self.expect_retry().await;
        // Freeze only the backoff. Let real socket I/O run without Tokio's
        // automatic time jumps racing HTTP and worker handshake timeouts.
        pause();
        let early = Duration::from_secs(seconds) - Duration::from_millis(250);
        assert!(
            timeout(early, self.listener.accept()).await.is_err(),
            "retried before {seconds}s"
        );
        advance(Duration::from_millis(300)).await;
        resume();
        timeout(Duration::from_secs(1), self.health())
            .await
            .expect("gateway was not probed after backoff")
    }

    async fn terminal_error(&mut self) -> anyhow::Error {
        let error = timeout(Duration::from_secs(1), self.events.next())
            .await
            .expect("preflight failed to stop before the next retry")
            .unwrap()
            .unwrap_err();
        assert!(self.events.next().await.is_none());
        // Even after a full backoff, there must not be a delayed probe,
        // worker attachment, turn submission, or cancel for a nonexistent ID.
        pause();
        advance(Duration::from_secs(21)).await;
        resume();
        assert!(
            timeout(Duration::from_millis(50), next_request(&self.listener))
                .await
                .is_err()
        );
        error
    }
}

async fn reject_health(mut socket: BufReader<TcpStream>, status: StatusCode) {
    let response = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    socket
        .get_mut()
        .write_all(response.as_bytes())
        .await
        .unwrap();
}

#[tokio::test]
async fn only_legacy_gateways_get_a_parallel_progress_request() {
    for stream in [true, false] {
        let session = if stream {
            "push-progress"
        } else {
            "poll-progress"
        };
        let mut turn = Preflight::start(session, &[Message::user("hello")]).await;
        let mut caps = vec![
            "turn_context.v1",
            "turns.cancel.v1",
            "turns.progress.v1",
            "env.sandbox.v1",
        ];
        if stream {
            caps.push("turns.stream.v1");
        }
        let mut health = turn.health().await;
        reply(
            &mut health,
            "application/json",
            &json!({"capabilities":caps}).to_string(),
        )
        .await;
        let mut post = None;
        let mut polls = 0;
        for _ in 0..if stream { 1 } else { 2 } {
            let (socket, _) = timeout(Duration::from_secs(3), turn.listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut socket = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(socket.read_line(&mut headers).await.unwrap(), 0);
            }
            assert!(!headers.to_ascii_lowercase().contains("authorization:"));
            assert!(!headers.contains("env.sandbox.v1"));
            if headers.starts_with("POST ") {
                assert!(headers.starts_with(&format!("POST /v1/sessions/{session}/turn ")));
                let mut body = vec![0; header(&headers, "content-length").parse().unwrap()];
                socket.read_exact(&mut body).await.unwrap();
                assert!(post.replace(socket).is_none());
            } else {
                assert!(headers.starts_with("GET ") && headers.contains("/progress "));
                polls += 1;
                reply(&mut socket, "application/json", r#"{"seq":1,"text":"ok"}"#).await;
            }
        }
        let mut post = post.unwrap();
        if stream {
            // Leave the POST awaiting headers for more than two legacy ticks.
            assert!(
                timeout(Duration::from_millis(350), turn.listener.accept())
                    .await
                    .is_err()
            );
            let end = json!({"type":"end","status":"200 OK","body":r#"{"response":"ok"}"#});
            reply(&mut post, "text/event-stream", &format!("data: {end}\n\n")).await;
        } else {
            assert_eq!(polls, 1);
            reply(&mut post, "application/json", r#"{"response":"ok"}"#).await;
        }
        let mut ends = 0;
        while let Some(event) = turn.events.next().await {
            if matches!(event.unwrap(), StreamEvent::MessageEnd { .. }) {
                ends += 1;
            }
        }
        assert_eq!(ends, 1);
    }
}

#[tokio::test]
async fn network_hint_rechecks_gateway_before_backoff_and_is_not_proof_of_recovery() {
    use crate::network_retry::test_hooks::{TestNetworkHooks, with_test_network_hooks};
    use std::sync::Arc;
    let home = AuthTestSandbox::new().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let session = "preflight-hint";
    let worker = exec_worker::ExecutionWorker::new(home.root().to_owned());
    worker.set_session_id(session);
    let env = worker.client_env.to_string();
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let native = NativeTurn {
        local_input: None,
        execution: &worker,
        generation: worker.generation(),
        progress: &tx,
        grant_lifecycle: None,
        interleaves: None,
    };
    let (armed, mut waits) = tokio::sync::mpsc::unbounded_channel();
    let mut hooks = TestNetworkHooks::from_probe_sequence(vec![]);
    hooks.probe = Arc::new(|| panic!("do not substitute a public internet probe"));
    hooks.wait = Arc::new(move |delay| {
        let (wake, event) = tokio::sync::oneshot::channel();
        armed.send((delay, wake)).unwrap();
        Box::pin(async move { event.await.unwrap() })
    });
    let server = async {
        let _worker = accept_worker(&listener, session, &env).await;
        for (seconds, hint) in [(2, false), (4, true), (2, true)] {
            let (socket, headers) = next_request(&listener).await;
            assert!(headers.starts_with("GET /health "));
            reject_health(socket, StatusCode::SERVICE_UNAVAILABLE).await;
            let (delay, wake) = waits.recv().await.unwrap();
            assert_eq!(delay, Duration::from_secs(seconds));
            wake.send(hint).unwrap();
        }
        let (mut socket, headers) = next_request(&listener).await;
        assert!(headers.starts_with("GET /health "));
        reply(
            &mut socket,
            "application/json",
            r#"{"capabilities":["turn_context.v1","turns.cancel.v1"]}"#,
        )
        .await;
        let _replacement = accept_worker(&listener, session, &env).await;
        let (mut socket, headers) = next_request(&listener).await;
        assert!(headers.starts_with(&format!("POST /v1/sessions/{session}/turn ")));
        let mut body = vec![0; header(&headers, "content-length").parse().unwrap()];
        socket.read_exact(&mut body).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<TurnRequest>(&body).unwrap().prompt,
            "hello"
        );
        reply(&mut socket, "application/json", r#"{"response":"ok"}"#).await;
    };
    let client = with_test_network_hooks(
        hooks,
        send_turn_detailed(
            &url,
            session,
            "grant",
            "anthropic",
            "hello",
            None,
            Some(&native),
        ),
    );
    let ((), result) = timeout(Duration::from_secs(2), async {
        tokio::join!(server, client)
    })
    .await
    .expect("probe waited for the fallback timer");
    assert_eq!(result.unwrap().response, "ok");
}

#[tokio::test]
async fn prolonged_gateway_outage_rechecks_health_before_one_native_submission() {
    let session = "preflight-recovery";
    let messages = [
        Message::user("first prompt"),
        Message::assistant_text("first answer"),
        Message::user_with_images("second prompt", vec![("image/png".into(), "image".into())]),
    ];
    timeout(Duration::from_secs(180), async {
        let mut turn = Preflight::start(session, &messages).await;
        drop(turn.health().await);
        for seconds in [2, 4, 8, 16, 20] {
            reject_health(
                turn.retry_health(seconds).await,
                StatusCode::SERVICE_UNAVAILABLE,
            )
            .await;
        }
        // The health endpoint can come back before worker upgrades do.
        turn.recover_health(20).await;
        let (mut stalled, headers) = next_request(&turn.listener).await;
        assert!(headers.starts_with(&format!("POST /v1/sessions/{session}/worker ")));
        pause();
        advance(Duration::from_secs(16)).await;
        resume();
        turn.recover_health(20).await;
        assert_eq!(stalled.read_line(&mut String::new()).await.unwrap(), 0);
        let _replacement = accept_worker(&turn.listener, session, &turn.client_env).await;
        let (mut socket, headers) = next_request(&turn.listener).await;
        assert!(headers.starts_with(&format!("POST /v1/sessions/{session}/turn ")));
        let mut body = vec![0; header(&headers, "content-length").parse().unwrap()];
        socket.read_exact(&mut body).await.unwrap();
        let request: TurnRequest = serde_json::from_slice(&body).unwrap();
        assert_eq!(request.prompt, "second prompt");
        let context = request.context.unwrap();
        assert_eq!(context.system.as_deref(), Some("test system"));
        assert_eq!(context.history, [json!(messages[0]), json!(messages[1])]);
        assert_eq!(context.current_message, Some(json!(messages[2])));
        reply(
            &mut socket,
            "application/json",
            r#"{"response":"recovered"}"#,
        )
        .await;

        let mut text = String::new();
        let mut ends = 0;
        while let Some(event) = turn.events.next().await {
            match event.unwrap() {
                StreamEvent::TextDelta(delta) => text.push_str(&delta),
                StreamEvent::MessageEnd { .. } => ends += 1,
                StreamEvent::ConnectionPhase { .. } | StreamEvent::StatusDetail { .. } => {}
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert_eq!(text, "recovered");
        assert_eq!(ends, 1);
        assert!(
            timeout(Duration::from_millis(50), next_request(&turn.listener))
                .await
                .is_err()
        );
    })
    .await
    .expect("native turn did not recover after the gateway became healthy");
}

#[tokio::test]
async fn lost_post_response_after_reconnect_does_not_restart_preflight() {
    timeout(Duration::from_secs(40), async {
        let session = "preflight-lost-response";
        let mut turn = Preflight::start(session, &[Message::user("submit once")]).await;
        reject_health(turn.health().await, StatusCode::BAD_GATEWAY).await;
        turn.recover_health(2).await;
        let _replacement = accept_worker(&turn.listener, session, &turn.client_env).await;
        let (mut socket, headers) = next_request(&turn.listener).await;
        assert!(headers.starts_with(&format!("POST /v1/sessions/{session}/turn ")));
        let mut body = vec![0; header(&headers, "content-length").parse().unwrap()];
        socket.read_exact(&mut body).await.unwrap();
        drop(socket);
        // Drain the one reconnect notice. Only a terminal error may follow.
        turn.expect_retry().await;
        assert_unknown(turn.terminal_error().await);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stop_during_health_backoff_prevents_submission() {
    use jcode_provider_core::recovery::{TurnStop, turn_stop};

    timeout(Duration::from_secs(40), async {
        let session = "preflight-stop";
        let mut turn = Preflight::start(session, &[Message::user("do not submit")]).await;
        reject_health(turn.health().await, StatusCode::SERVICE_UNAVAILABLE).await;
        turn.expect_retry().await;
        crate::turn_cancel_registry::remote::fire(session);
        let error = turn.terminal_error().await;
        assert_eq!(turn_stop(&format!("{error:#}")), Some(TurnStop::Cancelled));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn permanent_health_rejection_ends_recovery_without_submission() {
    timeout(Duration::from_secs(40), async {
        let mut turn =
            Preflight::start("preflight-denied", &[Message::user("do not submit")]).await;
        reject_health(turn.health().await, StatusCode::SERVICE_UNAVAILABLE).await;
        reject_health(turn.retry_health(2).await, StatusCode::FORBIDDEN).await;
        let error = turn.terminal_error().await;
        assert_eq!(
            error.downcast_ref::<reqwest::Error>().unwrap().status(),
            Some(StatusCode::FORBIDDEN)
        );
    })
    .await
    .unwrap();
}

const GATEWAY: &str = "https://runtime.example.invalid";
const API_BASE: &str = "https://runtime.example.invalid/v1";

#[tokio::test]
async fn mobile_command_is_only_on_the_matching_first_authorized_native_post() -> Result<()> {
    use crate::message::Role;
    use crate::session::{Session, StoredDisplayRole};
    use continuity::tests::{Fixture, SID};
    use continuity::{Tracking, with_mobile_command};
    use reqwest::header::{AUTHORIZATION, HeaderValue};

    const HEADER: &str = "x-jcode-mobile-command";
    let _home = Fixture::new().await?;
    let command = uuid::Uuid::new_v4();
    let first_input = async |owner: &str, sid: &str, role| -> Result<Arc<continuity::LocalInput>> {
        let mut session = Session::create_with_id(sid.into(), None, None);
        session.apply_route(crate::session::Route {
            provider_key: Some("serverless".into()),
            ..session.route()
        });
        let permit = continuity::admit(&session, "serverless")?;
        session.add_message_with_display_role(Role::User, Message::user("phone").content, role);
        with_mobile_command(owner, Some(command), async {
            let bind = |session: &Session| Tracking::new(session, "serverless", permit.as_ref());
            let current = || async { Tracking::current().unwrap() };
            let first = bind(&session)?.bind(current()).await;
            // A second input under the same outer turn has no receipt.
            session.add_message(Role::User, Message::user("next").content);
            let next = bind(&session)?.bind(current()).await;
            assert!(next.mobile_command(sid).is_none());
            Ok(first)
        })
        .await
    };
    for (owner, sid, role) in [
        (SID, SID, Some(StoredDisplayRole::System)),
        ("session_other", SID, None),
        ("native", "native", None),
        ("session_", "session_", None),
        ("session_exec-a", "session_exec-a", None),
    ] {
        assert!(
            first_input(owner, sid, role)
                .await?
                .mobile_command(sid)
                .is_none()
        );
    }
    let input = first_input(SID, SID, None).await?;
    // Like ServerlessGatewayProvider::complete, carry the input, not task
    // locals, across the spawn. Build real requests without contacting prod.
    tokio::spawn(async move {
        assert!(Tracking::current().is_none());
        let _gateway = jcode_env::EnvVarGuard::set("JCODE_SERVERLESS_URL", GATEWAY);
        let _base = jcode_env::EnvVarGuard::set("JCODE_API_BASE", API_BASE);
        let bearer = || Some(HeaderValue::from_static("Bearer fixture"));
        for kind in [PostKind::Initial, PostKind::WithoutDevice] {
            for scoped in [false, true] {
                let (client, post, url) =
                    turn_post(GATEWAY, SID, kind, scoped, None, Some(&input), bearer)?;
                let path = if scoped { "scoped-turn" } else { "turn" };
                assert!(url.ends_with(&format!("/{SID}/{path}")));
                let turn_id = uuid::Uuid::new_v4().to_string();
                let request = post.header(TURN_ID_HEADER, &turn_id).build()?;
                let headers = request.headers();
                assert!(headers.contains_key(AUTHORIZATION));
                assert_eq!(headers.get_all(HEADER).iter().count(), 1);
                assert_eq!(headers[HEADER], command.to_string());
                assert_eq!(headers[TURN_ID_HEADER], turn_id);
                assert!(!client.get(url).build()?.headers().contains_key(HEADER));
            }
        }
        for (url, sid, kind, auth) in [
            (GATEWAY, SID, PostKind::Initial, false),
            (GATEWAY, SID, PostKind::Resume, true),
            (GATEWAY, "session_other", PostKind::Initial, true),
            (
                "https://runtime.example.invalid.example",
                SID,
                PostKind::Initial,
                true,
            ),
            (
                "https://runtime.example.invalid/",
                SID,
                PostKind::Initial,
                true,
            ),
        ] {
            for scoped in [false, true] {
                let (_, post, _) = turn_post(url, sid, kind, scoped, None, Some(&input), || {
                    if auth { bearer() } else { None }
                })?;
                assert!(!post.build()?.headers().contains_key(HEADER));
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

#[tokio::test]
async fn sandbox_headers_are_request_local_and_only_for_the_canonical_initial_post() {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let _gateway = jcode_env::EnvVarGuard::set("JCODE_SERVERLESS_URL", GATEWAY);
    let _base = jcode_env::EnvVarGuard::set("JCODE_API_BASE", API_BASE);

    use reqwest::header::{AUTHORIZATION, HeaderValue};
    let (client, post, _) = turn_post(
        GATEWAY,
        "native",
        PostKind::Initial,
        false,
        None,
        None,
        || {
            let mut bearer = HeaderValue::from_static("Bearer synthetic-key");
            bearer.set_sensitive(true);
            Some(bearer)
        },
    )
    .unwrap();
    let post = post.build().unwrap();
    assert_eq!(post.method(), reqwest::Method::POST);
    assert_eq!(
        post.url().as_str(),
        "https://runtime.example.invalid/v1/sessions/native/turn"
    );
    assert_eq!(
        post.headers()[CAPABILITIES_HEADER],
        "turns.v1,turns.recovery.v1,env.sandbox.v1"
    );
    assert_eq!(post.headers()[AUTHORIZATION], "Bearer synthetic-key");
    assert!(!post.headers().contains_key("x-jcode-mobile-command"));
    assert!(post.headers()[AUTHORIZATION].is_sensitive());
    assert!(!format!("{post:?}").contains("synthetic-key"));
    let other = client
        .get("https://runtime.example.invalid/v1/sessions/native/turns/id/result")
        .build()
        .unwrap();
    assert!(!other.headers().contains_key(AUTHORIZATION));
    assert!(!other.headers().contains_key(CAPABILITIES_HEADER));

    for (url, session, resumed) in [
        (GATEWAY, "native", true),
        (GATEWAY, "native?signature=custom", false),
        ("https://runtime.example.invalid/", "native", false),
        (
            "https://runtime.example.invalid?sig=custom",
            "native",
            false,
        ),
        ("https://runtime.example.invalid.example", "native", false),
    ] {
        let (_, post, _) = turn_post(
            url,
            session,
            if resumed {
                PostKind::Resume
            } else {
                PostKind::Initial
            },
            false,
            None,
            None,
            || panic!("unexpected login lookup"),
        )
        .unwrap();
        let post = post.build().unwrap();
        if resumed {
            assert_eq!(post.url().path(), "/v1/sessions/native/resume");
        }
        assert_eq!(
            post.headers()[CAPABILITIES_HEADER],
            "turns.v1,turns.recovery.v1"
        );
        assert!(!post.headers().contains_key(AUTHORIZATION));
    }
    assert!(
        turn_post(
            GATEWAY,
            "native",
            PostKind::WithoutDevice,
            false,
            None,
            None,
            || None
        )
        .is_err()
    );
    let (_, offline, _) = turn_post(
        GATEWAY,
        "native",
        PostKind::WithoutDevice,
        true,
        None,
        None,
        || Some(HeaderValue::from_static("Bearer fixture")),
    )
    .unwrap();
    let offline = offline.build().unwrap();
    assert!(offline.headers().contains_key(AUTHORIZATION));
    assert_eq!(offline.url().path(), "/v1/sessions/native/scoped-turn");
    let (_, ordinary, _) = turn_post(
        GATEWAY,
        "native",
        PostKind::Initial,
        false,
        None,
        None,
        || None,
    )
    .unwrap();
    let ordinary = ordinary.build().unwrap();
    assert!(!ordinary.headers().contains_key(AUTHORIZATION));
    assert_eq!(
        ordinary.headers()[CAPABILITIES_HEADER],
        "turns.v1,turns.recovery.v1"
    );
}
