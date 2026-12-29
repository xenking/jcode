//! Client request correlation against a scripted harness on a real socket pair.

#![cfg(unix)]

use jcode_harness_api::{
    API_VERSION_MAJOR, ApiEvent, ApiRequest, ClientFrame, ModelRouteInfo, ServerFrame, SessionInfo,
    TextMatch, read_frame, write_frame,
};
use jcode_sdk::{ConnectOptions, JcodeClient, SearchTextOptions, Transport};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::channel;
use std::time::Duration;

#[path = "client_behavior/history_trace.rs"]
mod history_trace;
#[path = "client_behavior/protocol_disconnect.rs"]
mod protocol_disconnect;
#[path = "client_behavior/protocol_partial_disconnect.rs"]
mod protocol_partial_disconnect;
#[path = "client_behavior/search_sessions.rs"]
mod search_sessions;
#[path = "client_behavior/session_workspace.rs"]
mod session_workspace;
#[path = "client_behavior/side_questions.rs"]
mod side_questions;
#[path = "client_behavior/swarm_status.rs"]
mod swarm_status;
#[path = "client_behavior/usage.rs"]
mod usage;

/// A socket-pair transport, so the test drives the client over the same code
/// path a real connection uses.
struct PairTransport(UnixStream);

impl Transport for PairTransport {
    fn split(
        self: Box<Self>,
    ) -> jcode_sdk::Result<(Box<dyn BufRead + Send>, Box<dyn Write + Send>)> {
        let writer = self.0.try_clone().expect("socket pair must clone");
        Ok((Box::new(BufReader::new(self.0)), Box::new(writer)))
    }
}

fn session(id: &str) -> SessionInfo {
    serde_json::from_value(serde_json::json!({"session_id": id, "status": "idle"})).unwrap()
}

/// Start a fake harness on one end of a socket pair. `handle` is called for
/// every client frame with a writer for replies.
fn fake_harness(handle: impl Fn(&ClientFrame, &mut dyn Write) + Send + 'static) -> JcodeClient {
    fake_harness_with_identity(None, handle)
}

fn fake_harness_with_identity(
    runtime_identity: Option<jcode_sdk::api::ServingIdentity>,
    handle: impl Fn(&ClientFrame, &mut dyn Write) + Send + 'static,
) -> JcodeClient {
    let (ours, theirs) = UnixStream::pair().expect("socket pair");
    std::thread::spawn(move || {
        let mut reader = BufReader::new(theirs.try_clone().expect("clone"));
        let mut writer = theirs;
        while let Ok(frame) = read_frame::<_, ClientFrame>(&mut reader) {
            // The handshake is boilerplate every test would repeat.
            if let ApiRequest::Hello { .. } = frame.request {
                let reply = ServerFrame {
                    v: API_VERSION_MAJOR,
                    reply_to: Some(frame.id),
                    event: ApiEvent::HelloOk {
                        runtime_identity: runtime_identity.clone(),
                        version: API_VERSION_MAJOR,
                        server: "fake-harness/1.0".to_string(),
                        capabilities: vec!["sessions".to_string()],
                    },
                };
                write_frame(&mut writer, &reply).expect("hello reply");
                continue;
            }
            handle(&frame, &mut writer);
        }
    });
    JcodeClient::connect_with(
        Box::new(PairTransport(ours)),
        ConnectOptions {
            request_timeout: Some(Duration::from_secs(5)),
            ensure_runtime: false,
            ..Default::default()
        },
    )
    .expect("handshake must succeed")
}

fn reply(frame: &ClientFrame, event: ApiEvent, writer: &mut dyn Write) {
    let out = ServerFrame {
        v: API_VERSION_MAJOR,
        reply_to: Some(frame.id),
        event,
    };
    write_frame(&mut { writer }, &out).expect("reply");
}

fn push(event: ApiEvent, writer: &mut dyn Write) {
    let out = ServerFrame {
        v: API_VERSION_MAJOR,
        reply_to: None,
        event,
    };
    write_frame(&mut { writer }, &out).expect("push");
}

/// The handshake populates the server identity and capabilities, which is how
/// a client decides what it may depend on.
#[test]
fn the_handshake_reports_the_server_and_its_capabilities() {
    let client = fake_harness(|_, _| {});
    assert_eq!(client.server, "fake-harness/1.0");
    assert!(client.supports("sessions"));
    assert!(
        !client.supports("permissions"),
        "a capability the server did not advertise must not be claimed"
    );
}

#[test]
fn handshake_and_clone_retain_the_bridge_serving_generation() {
    let identity = jcode_sdk::api::ServingIdentity {
        pid: 42,
        binary_path: "/bundle/jcode".into(),
        git_hash: "bundle-hash".into(),
        version_label: Some("bundle".into()),
        reload_id: None,
        generation: 1,
    };
    let client = fake_harness_with_identity(Some(identity.clone()), |_, _| {});
    assert_eq!(client.runtime_identity.as_ref(), Some(&identity));
    assert_eq!(client.clone().runtime_identity.as_ref(), Some(&identity));
    assert!(fake_harness(|_, _| {}).runtime_identity.is_none());
}

#[path = "client_behavior/soft_interrupt_tests.rs"]
mod soft_interrupt_tests;

#[test]
fn history_snapshot_has_an_exact_reader_boundary_for_repeated_prompts() {
    let prompt = || ApiEvent::PeerUserMessage {
        session_id: "s".into(),
        content: "again".into(),
    };
    let client = fake_harness(move |frame, writer| {
        assert!(matches!(frame.request, ApiRequest::GetHistory { .. }));
        push(
            ApiEvent::PeerUserMessage {
                session_id: "other".into(),
                content: "unrelated".into(),
            },
            writer,
        );
        push(prompt(), writer);
        reply(
            frame,
            ApiEvent::History {
                session_id: "s".into(),
                messages: vec![jcode_sdk::HistoryMessage {
                    role: "user".into(),
                    content: "again".into(),
                    id: Some("row-1".into()),
                    timestamp_ms: None,
                    author: None,
                    attachments: vec![],
                    ask: None,
                    memory: None,
                    tool: None,
                    response_stats: None,
                }],
                images: vec![],
            },
            writer,
        );
        push(prompt(), writer);
    });
    let stream = client.events(Some("s"));
    let observer = client.events(Some("s"));
    for _ in 0..8 {
        let snapshot = stream.history_snapshot(&client, "s").unwrap();
        assert_eq!(snapshot.messages[0].content, "again");
        assert_eq!(snapshot.messages[0].id.as_deref(), Some("row-1"));
        assert_eq!(snapshot.preceding, vec![prompt()]);
        assert_eq!(stream.next_timeout(Duration::from_secs(2)), Some(prompt()));
        assert_eq!(
            observer.next_timeout(Duration::from_secs(2)),
            Some(prompt())
        );
        assert_eq!(
            observer.next_timeout(Duration::from_secs(2)),
            Some(prompt())
        );
    }
}

#[test]
fn failed_snapshot_does_not_consume_live_events_or_cross_connections() {
    let client = fake_harness(|frame, writer| {
        push(
            ApiEvent::PeerUserMessage {
                session_id: "s".into(),
                content: "keep".into(),
            },
            writer,
        );
        reply(
            frame,
            ApiEvent::Error {
                code: jcode_sdk::api::ErrorCode::Internal,
                message: "try again".into(),
            },
            writer,
        );
    });
    let other = fake_harness(|_, _| panic!("wrong connection"));
    let stream = client.events(None);
    assert!(
        matches!(stream.history_snapshot(&other, "s"), Err(e) if e.kind == jcode_sdk::ErrorKind::InvalidOption)
    );
    assert!(stream.history_snapshot(&client, "s").is_err());
    assert!(
        matches!(stream.next_timeout(Duration::ZERO), Some(ApiEvent::PeerUserMessage { content, .. }) if content == "keep")
    );
}

#[path = "client_behavior/runtime_and_files.rs"]
mod runtime_and_files;

/// An error frame becomes a typed failure with the wire code, so a caller can
/// branch on the cause rather than matching on prose.
#[test]
fn an_error_frame_becomes_a_typed_failure() {
    let client = fake_harness(|frame, writer| {
        reply(
            frame,
            ApiEvent::Error {
                code: jcode_harness_api::ErrorCode::UnknownSession,
                message: "no such session".to_string(),
            },
            writer,
        );
    });
    let error = client.attach_session("gone").expect_err("must fail");
    assert_eq!(error.code(), "unknown_session");
    assert!(error.message.contains("no such session"));
}

/// A reply of the wrong kind is a distinct failure from a harness error: it
/// means the client and server disagree about the protocol, not that the
/// request was refused.
#[test]
fn a_reply_of_the_wrong_kind_is_reported_as_such() {
    let client = fake_harness(|frame, writer| reply(frame, ApiEvent::Pong, writer));
    let error = client.list_sessions().expect_err("must fail");
    assert_eq!(error.code(), "unexpected_reply");
}

/// Two subscriptions both see every event: one loop rendering the session must
/// not starve another waiting for a single acknowledgement.
#[test]
fn every_subscriber_sees_every_event() {
    let (ready_tx, ready_rx) = channel();
    let client = fake_harness(move |frame, writer| {
        if let ApiRequest::Ping = frame.request {
            reply(frame, ApiEvent::Pong, writer);
            for i in 0..3 {
                push(
                    ApiEvent::TextDelta {
                        message_id: None,
                        session_id: "s1".to_string(),
                        text: format!("chunk{i}"),
                    },
                    writer,
                );
            }
            push(
                ApiEvent::TurnDone {
                    session_id: "s1".to_string(),
                    success: None,
                    stop_reason: None,
                    pending_soft_interrupts: None,
                },
                writer,
            );
            let _ = ready_tx.send(());
        }
    });

    let first = client.events(Some("s1"));
    let second = client.events(None);
    client.ping().expect("ping");
    ready_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the fake harness must have pushed its events");

    for stream in [&first, &second] {
        let mut text = String::new();
        loop {
            match stream.next_timeout(Duration::from_secs(5)) {
                Some(ApiEvent::TextDelta { text: chunk, .. }) => text.push_str(&chunk),
                Some(ApiEvent::TurnDone { .. }) | None => break,
                Some(_) => continue,
            }
        }
        assert_eq!(text, "chunk0chunk1chunk2");
    }
}

/// A session filter keeps another session's stream out. A dashboard attached
/// to one session must not render another's deltas into it.
#[test]
fn a_filtered_subscription_only_sees_its_own_session() {
    let client = fake_harness(|frame, writer| {
        if let ApiRequest::Ping = frame.request {
            reply(frame, ApiEvent::Pong, writer);
            push(
                ApiEvent::TextDelta {
                    message_id: None,
                    session_id: "other".to_string(),
                    text: "not mine".to_string(),
                },
                writer,
            );
            push(
                ApiEvent::TextDelta {
                    message_id: None,
                    session_id: "mine".to_string(),
                    text: "mine".to_string(),
                },
                writer,
            );
        }
    });
    let stream = client.events(Some("mine"));
    client.ping().expect("ping");
    match stream.next_timeout(Duration::from_secs(5)) {
        Some(ApiEvent::TextDelta {
            text, session_id, ..
        }) => {
            assert_eq!(session_id, "mine");
            assert_eq!(text, "mine", "the other session's delta leaked through");
        }
        other => panic!("expected a text delta for `mine`, got {other:?}"),
    }
}

include!("client_behavior/turn_cases.rs");

#[test]
fn mobile_close_only_reaches_the_named_attachment() {
    let client = fake_harness(|frame, writer| {
        push(
            ApiEvent::MobileSessionCloseRequested {
                session_id: "mine".into(),
                expires_at_ms: 123,
            },
            writer,
        );
        reply(frame, ApiEvent::Pong, writer);
    });
    let mine = client.events(Some("mine"));
    let other = client.events(Some("other"));
    client.ping().unwrap();
    assert!(matches!(
        mine.next_timeout(Duration::ZERO),
        Some(ApiEvent::MobileSessionCloseRequested { session_id, expires_at_ms: 123 }) if session_id == "mine"
    ));
    assert!(other.next_timeout(Duration::ZERO).is_none());
}

#[test]
fn run_sends_mixed_image_and_video_attachments() {
    let (sent, received) = channel();
    let client = fake_harness(move |frame, writer| {
        let ApiRequest::SendMessage {
            session_id, images, ..
        } = &frame.request
        else {
            panic!("expected a message");
        };
        sent.send(images.clone()).unwrap();
        push(
            ApiEvent::MessageAccepted {
                session_id: session_id.clone(),
            },
            writer,
        );
        push(
            ApiEvent::TurnDone {
                session_id: session_id.clone(),
                success: None,
                stop_reason: None,
                pending_soft_interrupts: None,
            },
            writer,
        );
    });
    let images = vec![
        ("image/png".into(), "aW1hZ2U=".into()),
        ("video/webm".into(), "GkXfow==".into()),
    ];
    client
        .run(
            "s1",
            "Compare",
            jcode_sdk::RunOptions {
                images: images.clone(),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        received.recv_timeout(Duration::from_secs(5)).unwrap(),
        images
    );
}

#[test]
fn run_usage_is_latest_call_and_does_not_retain_previous_cache_counters() {
    let client = fake_harness(|frame, writer| {
        if let ApiRequest::SendMessage { session_id, .. } = &frame.request {
            for (input, cache_read_input, cache_creation_input) in
                [(10, Some(2), Some(3)), (20, None, None)]
            {
                push(
                    ApiEvent::TokenUsage {
                        session_id: session_id.clone(),
                        input,
                        output: 5,
                        prompt_tokens: None,
                        cache_read_input,
                        cache_creation_input,
                        cache_write_ttls: None,
                        pricing: None,
                        effective_budget: None,
                    },
                    writer,
                );
            }
            push(
                ApiEvent::TurnDone {
                    session_id: session_id.clone(),
                    success: None,
                    stop_reason: None,
                    pending_soft_interrupts: None,
                },
                writer,
            );
        }
    });
    let usage = client
        .run("s1", "hi", Default::default())
        .expect("the turn must complete")
        .usage
        .expect("usage");
    assert_eq!(usage.input, 20);
    assert_eq!(usage.output, 5);
    assert_eq!(usage.cache_read_input, None);
    assert_eq!(usage.cache_creation_input, None);
}

/// An error mid-turn fails `run` rather than hanging: the harness sends `error`
/// *instead of* `done`, so a client waiting only for `turn_done` waits forever.
#[test]
fn an_error_mid_turn_fails_the_run_instead_of_hanging() {
    let client = fake_harness(|frame, writer| {
        if let ApiRequest::SendMessage { session_id, .. } = &frame.request {
            push(
                ApiEvent::MessageAccepted {
                    session_id: session_id.clone(),
                },
                writer,
            );
            push(
                ApiEvent::Error {
                    code: jcode_harness_api::ErrorCode::Internal,
                    message: "provider exploded".to_string(),
                },
                writer,
            );
        }
    });
    let error = client
        .run("s1", "hi", Default::default())
        .expect_err("must fail");
    assert_eq!(error.code(), "internal");
    assert!(error.message.contains("provider exploded"));
}

/// When the harness goes away, in-flight requests fail instead of blocking on
/// a reply that can never arrive.
#[test]
fn a_lost_connection_fails_requests_in_flight() {
    let (ours, theirs) = UnixStream::pair().expect("socket pair");
    std::thread::spawn(move || {
        let mut reader = BufReader::new(theirs.try_clone().expect("clone"));
        let mut writer = theirs;
        let hello: ClientFrame = read_frame(&mut reader).expect("hello");
        write_frame(
            &mut writer,
            &ServerFrame {
                v: API_VERSION_MAJOR,
                reply_to: Some(hello.id),
                event: ApiEvent::HelloOk {
                    runtime_identity: None,
                    version: API_VERSION_MAJOR,
                    server: "fake/1.0".to_string(),
                    capabilities: vec![],
                },
            },
        )
        .expect("hello reply");
        let _: ClientFrame = read_frame(&mut reader).expect("request");
        // Drop both ends: the client's pending request must be failed.
    });

    let client = JcodeClient::connect_with(
        Box::new(PairTransport(ours)),
        ConnectOptions {
            request_timeout: Some(Duration::from_secs(5)),
            ensure_runtime: false,
            ..Default::default()
        },
    )
    .expect("handshake");
    let error = client
        .ping()
        .expect_err("a dropped harness must fail the request");
    assert_eq!(error.code(), "disconnected");
    assert_eq!(client.disconnect_reason().unwrap().code(), "disconnected");
}

#[test]
fn model_switch_preserves_identity_and_catalog_events_around_the_reply() {
    let client = fake_harness(|frame, writer| {
        let ApiRequest::SetModel { session_id, model } = &frame.request else {
            panic!("unexpected request: {:?}", frame.request);
        };
        assert_eq!(session_id, "s1");
        assert_eq!(model, "openai-api:new-model");
        push(
            ApiEvent::ConnectionPhase {
                session_id: session_id.clone(),
                phase: "connecting".into(),
            },
            writer,
        );
        // The stream can interleave with a synchronous command in either order.
        push(
            ApiEvent::ModelInfo {
                session_id: session_id.clone(),
                provider: Some("openai-api".into()),
                model: Some("new-model".into()),
                reasoning_effort: None,
                auth_method: None,
                account_masked_email: None,
                account_label: None,
            },
            writer,
        );
        reply(frame, ApiEvent::Ok, writer);
        push(
            ApiEvent::RuntimeInfo {
                speed_mode: Default::default(),
                speed_options: Vec::new(),
                session_id: session_id.clone(),
                provider: Some("openai-api".into()),
                model: Some("new-model".into()),
                reasoning_effort: None,
                auth_method: None,
                account_masked_email: None,
                account_label: None,
                routes: vec![ModelRouteInfo {
                    speed_options: Vec::new(),
                    reasoning_efforts: None,
                    usage: None,
                    model: "new-model".into(),
                    provider: "openai-api".into(),
                    api_method: "responses".into(),
                    available: true,
                    detail: "ready".into(),
                    account: None,
                    icon: None,
                }],
            },
            writer,
        );
    });
    let events = client.events(Some("s1"));
    let unrelated = client.events(Some("s2"));
    client
        .set_model("s1", "openai-api:new-model")
        .expect("model switch");
    assert!(matches!(
        events.next_timeout(Duration::from_secs(1)),
        Some(ApiEvent::ConnectionPhase { .. })
    ));
    assert!(matches!(events.next_timeout(Duration::from_secs(1)),
        Some(ApiEvent::ModelInfo { model, .. }) if model.as_deref() == Some("new-model")));
    assert!(matches!(events.next_timeout(Duration::from_secs(1)),
        Some(ApiEvent::RuntimeInfo { routes, .. }) if routes.len() == 1 && routes[0].available));
    assert!(unrelated.next_timeout(Duration::from_millis(20)).is_none());
}

#[test]
fn model_switch_refusal_is_a_typed_error_not_a_success() {
    let client = fake_harness(|frame, writer| {
        assert!(matches!(frame.request, ApiRequest::SetModel { .. }));
        reply(
            frame,
            ApiEvent::Error {
                code: jcode_harness_api::ErrorCode::InvalidRequest,
                message: "provider credential is missing".into(),
            },
            writer,
        );
    });
    let error = client
        .set_model("s1", "unavailable-model")
        .expect_err("switch must fail");
    assert_eq!(
        error.kind,
        jcode_sdk::ErrorKind::Harness(jcode_harness_api::ErrorCode::InvalidRequest)
    );
    assert!(error.message.contains("credential"));
}

#[test]
fn peer_messages_are_filtered_by_session_over_sdk_transport() {
    let client = fake_harness(|frame, writer| {
        if let ApiRequest::Ping = frame.request {
            reply(frame, ApiEvent::Pong, writer);
            for session_id in ["other", "mine"] {
                push(
                    ApiEvent::PeerUserMessage {
                        session_id: session_id.into(),
                        content: "external prompt".into(),
                    },
                    writer,
                );
            }
        }
    });
    let stream = client.events(Some("mine"));
    let all = client.events(None);
    client.ping().expect("ping");
    assert!(
        matches!(stream.next_timeout(Duration::from_secs(5)), Some(ApiEvent::PeerUserMessage { session_id, content }) if session_id == "mine" && content == "external prompt")
    );
    for expected in ["other", "mine"] {
        assert!(
            matches!(all.next_timeout(Duration::from_secs(5)), Some(ApiEvent::PeerUserMessage {session_id, ..}) if session_id == expected)
        );
    }
}

#[test]
fn recovery_events_are_delivered_and_filtered_by_session() {
    let client = fake_harness(|frame, writer| {
        if let ApiRequest::Ping = frame.request {
            reply(frame, ApiEvent::Pong, writer);
            for session_id in ["other", "mine"] {
                push(
                    ApiEvent::SessionRecovery {
                        session_id: session_id.into(),
                        continuation_message: "continue task".into(),
                        reconnect_notice: Some("reconnected".into()),
                    },
                    writer,
                );
            }
        }
    });
    let stream = client.events(Some("mine"));
    let all = client.events(None);
    client.ping().expect("ping");
    assert_eq!(
        stream.next_timeout(Duration::from_secs(5)),
        Some(ApiEvent::SessionRecovery {
            session_id: "mine".into(),
            continuation_message: "continue task".into(),
            reconnect_notice: Some("reconnected".into()),
        })
    );
    for expected in ["other", "mine"] {
        assert!(
            matches!(all.next_timeout(Duration::from_secs(5)), Some(ApiEvent::SessionRecovery {session_id, ..}) if session_id == expected)
        );
    }
}

#[test]
fn send_system_reminder_is_hidden_and_does_not_wait_for_acceptance() {
    let (sent, received) = channel();
    let client = fake_harness(move |frame, _writer| {
        sent.send(frame.request.clone()).unwrap();
    });
    client
        .send_system_reminder("mine", "continue task")
        .unwrap();
    assert_eq!(
        received.recv_timeout(Duration::from_secs(5)).unwrap(),
        ApiRequest::SendMessage {
            attachments: Vec::new(),
            session_id: "mine".into(),
            content: String::new(),
            system_reminder: Some("continue task".into()),
            images: vec![],
            no_reply: false,
            resume_cache_pause: false,
        }
    );
}

#[test]
fn side_panel_events_hydrate_before_attach_and_route_only_to_matching_session() {
    let client = fake_harness(|frame, writer| {
        if let ApiRequest::AttachSession { session_id } = &frame.request {
            for sid in ["other", session_id.as_str()] {
                push(
                    ApiEvent::SidePanelState {
                        session_id: sid.into(),
                        snapshot: jcode_sdk::SidePanelSnapshot {
                            focus_revision: 0,
                            focused_page_id: Some("notes".into()),
                            pages: vec![jcode_sdk::SidePanelPage {
                                id: "notes".into(),
                                content: "# Notes".into(),
                                ..Default::default()
                            }],
                        },
                    },
                    writer,
                );
            }
            reply(
                frame,
                ApiEvent::Attached {
                    pending_ask_ids: None,
                    session: session(session_id),
                },
                writer,
            );
        }
    });
    let ours = client.events(Some("s1"));
    let other = client.events(Some("other"));
    let all = client.events(None);
    client.attach_session("s1").unwrap();
    for (stream, expected) in [(&ours, "s1"), (&other, "other")] {
        let event = stream.next_timeout(Duration::from_secs(1)).unwrap();
        assert!(
            matches!(event, ApiEvent::SidePanelState { session_id, snapshot } if session_id == expected && snapshot.pages[0].content == "# Notes")
        );
        assert!(stream.next_timeout(Duration::from_millis(20)).is_none());
    }
    for expected in ["other", "s1"] {
        assert!(
            matches!(all.next_timeout(Duration::from_secs(1)).unwrap(), ApiEvent::SidePanelState { session_id, .. } if session_id == expected)
        );
    }
}

#[test]
fn run_collects_framed_final_answer_and_retracts_completed_retry_output() {
    let client = fake_harness(|frame, writer| {
        if matches!(frame.request, ApiRequest::SendMessage { .. }) {
            reply(frame, ApiEvent::Ok, writer);
            for (id, chunks) in [
                ("narration", vec!["Checking", " logs"]),
                ("retry", vec!["wrong"]),
                ("answer", vec!["The cause is ", "the retry loop."]),
            ] {
                for text in chunks {
                    push(
                        ApiEvent::TextDelta {
                            session_id: "s1".into(),
                            message_id: Some(id.into()),
                            text: text.into(),
                        },
                        writer,
                    );
                    push(
                        ApiEvent::ReasoningDelta {
                            session_id: "s1".into(),
                            text: "thinking".into(),
                        },
                        writer,
                    );
                }
                push(
                    ApiEvent::TextDone {
                        session_id: "s1".into(),
                        message_id: Some(id.into()),
                    },
                    writer,
                );
            }
            push(
                ApiEvent::TextReplace {
                    session_id: "s1".into(),
                    message_id: Some("retry".into()),
                    text: "".into(),
                },
                writer,
            );
            push(
                ApiEvent::TurnDone {
                    session_id: "s1".into(),
                    success: None,
                    stop_reason: None,
                    pending_soft_interrupts: None,
                },
                writer,
            );
        }
    });
    let result = client.run("s1", "diagnose", Default::default()).unwrap();
    assert_eq!(result.text, "Checking logsThe cause is the retry loop.");
    assert_eq!(result.final_text, "The cause is the retry loop.");
    assert_eq!(result.messages.len(), 2);
    assert_eq!(result.messages[0].message_id.as_deref(), Some("narration"));
}

fn custom_tool() -> jcode_sdk::SessionToolDefinition {
    jcode_sdk::SessionToolDefinition {
        name: "greet".into(),
        description: "Greet a person".into(),
        parameters: serde_json::from_value(serde_json::json!({
            "type": "object", "properties": {"name": {"type": "string"}},
            "required": ["name"]
        }))
        .unwrap(),
    }
}

#[test]
fn session_tool_configuration_and_listing_preserve_typed_payloads() {
    let client = fake_harness(|frame, writer| match &frame.request {
        ApiRequest::ConfigureTools { session_id, tools } => {
            assert_eq!(session_id, "s1");
            assert_eq!(tools.enabled, Some(vec!["read".into(), "greet".into()]));
            assert_eq!(tools.disabled, vec!["bash"]);
            assert_eq!(
                serde_json::to_value(&tools.custom).unwrap(),
                serde_json::to_value(vec![custom_tool()]).unwrap()
            );
            reply(frame, ApiEvent::Ok, writer);
        }
        ApiRequest::ListTools { session_id } => {
            assert_eq!(session_id, "s1");
            reply(
                frame,
                ApiEvent::Tools {
                    session_id: session_id.clone(),
                    tools: vec![custom_tool()],
                },
                writer,
            );
        }
        other => panic!("unexpected request: {other:?}"),
    });
    client
        .configure_tools(
            "s1",
            jcode_sdk::ToolConfiguration {
                enabled: Some(vec!["read".into(), "greet".into()]),
                disabled: vec!["bash".into()],
                custom: vec![custom_tool()],
            },
        )
        .unwrap();
    let tools = client.list_tools("s1").unwrap();
    assert_eq!(
        serde_json::to_value(tools).unwrap(),
        serde_json::to_value(vec![custom_tool()]).unwrap()
    );
}

#[test]
fn custom_tool_events_are_session_filtered_and_results_preserve_success_and_failure() {
    let client = fake_harness(|frame, writer| match &frame.request {
        ApiRequest::SendMessage { session_id, .. } => {
            for (id, call_id) in [
                ("other", "ignore"),
                (session_id.as_str(), "success"),
                (session_id.as_str(), "failure"),
            ] {
                push(
                    ApiEvent::ToolCall {
                        session_id: id.into(),
                        call_id: call_id.into(),
                        name: "greet".into(),
                        input: serde_json::json!({"name": "Ada"}),
                    },
                    writer,
                );
            }
        }
        ApiRequest::ToolResult {
            session_id,
            call_id,
            output,
            error,
        } => {
            assert_eq!(session_id, "s1");
            match call_id.as_str() {
                "success" => {
                    assert_eq!(output, "Hello, Ada!");
                    assert_eq!(error, &None);
                }
                "failure" => {
                    assert_eq!(output, "");
                    assert_eq!(error.as_deref(), Some("unavailable"));
                }
                other => panic!("unexpected call id: {other}"),
            }
            reply(frame, ApiEvent::Ok, writer);
        }
        other => panic!("unexpected request: {other:?}"),
    });
    let events = client.events(Some("s1"));
    client
        .send_message("s1", "greet Ada", vec![], None)
        .unwrap();
    for expected in ["success", "failure"] {
        let event = events
            .next_timeout(Duration::from_secs(2))
            .expect("custom tool event");
        let ApiEvent::ToolCall {
            session_id,
            call_id,
            name,
            input,
        } = event
        else {
            panic!("unexpected event: {event:?}");
        };
        assert_eq!(call_id, expected);
        assert_eq!(name, "greet");
        assert_eq!(input, serde_json::json!({"name": "Ada"}));
        let (output, error) = if expected == "success" {
            ("Hello, Ada!", None)
        } else {
            ("", Some("unavailable".into()))
        };
        client
            .submit_tool_result(&session_id, &call_id, output, error)
            .unwrap();
    }
}

#[test]
fn session_tool_methods_propagate_harness_errors() {
    let client = fake_harness(|frame, writer| {
        reply(
            frame,
            ApiEvent::Error {
                code: jcode_sdk::api::ErrorCode::UnknownRequest,
                message: "session tools unavailable".into(),
            },
            writer,
        );
    });
    let errors = [
        client
            .configure_tools(
                "s1",
                jcode_sdk::ToolConfiguration {
                    enabled: None,
                    disabled: vec![],
                    custom: vec![],
                },
            )
            .unwrap_err(),
        client.list_tools("s1").unwrap_err(),
        client
            .submit_tool_result("s1", "call", "ok", None)
            .unwrap_err(),
    ];
    for error in errors {
        assert_eq!(
            error.kind,
            jcode_sdk::ErrorKind::Harness(jcode_sdk::api::ErrorCode::UnknownRequest)
        );
        assert!(error.to_string().contains("session tools unavailable"));
    }
}

#[test]
fn session_tool_methods_reject_unexpected_replies() {
    let client = fake_harness(|frame, writer| reply(frame, ApiEvent::Pong, writer));
    assert!(
        client
            .configure_tools(
                "s1",
                jcode_sdk::ToolConfiguration {
                    enabled: Some(vec![]),
                    disabled: vec![],
                    custom: vec![],
                }
            )
            .is_err()
    );
    assert!(client.list_tools("s1").is_err());
    assert!(client.submit_tool_result("s1", "call", "", None).is_err());
}

#[test]
fn agent_session_creation_rejects_an_older_harness() {
    let client = fake_harness(|_, _| panic!("unsupported creation must not be sent"));
    let error = client
        .create_session_with_options(jcode_sdk::CreateSessionOptions {
            agent_started: true,
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(error.kind, jcode_sdk::ErrorKind::UnsupportedCapability);
}

#[test]
fn create_session_options_preserve_system_prompt_wire_values() {
    use jcode_sdk::CreateSessionOptions;

    let (ours, theirs) = UnixStream::pair().expect("socket pair");
    let (tx, rx) = channel();
    let server = std::thread::spawn(move || {
        let mut reader = BufReader::new(theirs.try_clone().expect("clone"));
        let mut writer = theirs;
        for index in 0..7 {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read frame");
            let wire: serde_json::Value = serde_json::from_str(&line).expect("JSON frame");
            let frame: ClientFrame = serde_json::from_value(wire.clone()).expect("client frame");
            if index == 0 {
                reply(
                    &frame,
                    ApiEvent::HelloOk {
                        runtime_identity: None,
                        version: API_VERSION_MAJOR,
                        server: "fake-harness/1.0".into(),
                        capabilities: vec!["sessions".into(), "agent_started_session_v1".into()],
                    },
                    &mut writer,
                );
            } else {
                tx.send(wire).expect("capture wire");
                reply(
                    &frame,
                    ApiEvent::Attached {
                        pending_ask_ids: None,
                        session: session("created"),
                    },
                    &mut writer,
                );
            }
        }
    });
    let client = JcodeClient::connect_with(
        Box::new(PairTransport(ours)),
        ConnectOptions {
            request_timeout: Some(Duration::from_secs(5)),
            ensure_runtime: false,
            ..Default::default()
        },
    )
    .expect("connect");

    for prompt in [
        None,
        Some("Review precisely.\nKeep Unicode: λ".to_string()),
        Some(String::new()),
    ] {
        let created = client
            .create_session_with_options(CreateSessionOptions {
                working_dir: Some("/project".into()),
                system_prompt: prompt.clone(),
                ..Default::default()
            })
            .expect("create session");
        assert_eq!(created.session_id, "created");
        let wire = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("captured frame");
        assert_eq!(wire["req"], "create_session");
        assert_eq!(wire["working_dir"], "/project");
        assert_eq!(
            wire.get("system_prompt"),
            prompt
                .as_ref()
                .map(|s| serde_json::Value::String(s.clone()))
                .as_ref()
        );
    }
    client
        .create_session_with_options(CreateSessionOptions::default())
        .expect("default options");
    let wire = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("default frame");
    assert!(wire.get("system_prompt").is_none());
    assert!(wire.get("working_dir").is_none());
    client
        .create_session(Some("/legacy".into()))
        .expect("legacy API");
    let wire = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("legacy frame");
    assert!(wire.get("system_prompt").is_none());
    assert_eq!(wire["working_dir"], "/legacy");
    client
        .create_session_with_options(CreateSessionOptions {
            agent_started: true,
            ..Default::default()
        })
        .expect("agent session");
    let wire = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("agent frame");
    assert_eq!(wire["agent_started"], true);
    server.join().expect("server");
}

#[test]
fn set_session_env_sends_replacement_and_clear() {
    let (ours, theirs) = UnixStream::pair().expect("socket pair");
    let (tx, rx) = channel();
    let server = std::thread::spawn(move || {
        let mut reader = BufReader::new(theirs.try_clone().expect("clone"));
        let mut writer = theirs;
        for index in 0..3 {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read frame");
            let frame: ClientFrame = serde_json::from_str(&line).expect("client frame");
            if index == 0 {
                reply(
                    &frame,
                    ApiEvent::HelloOk {
                        runtime_identity: None,
                        version: API_VERSION_MAJOR,
                        server: "fake-harness/1.0".into(),
                        capabilities: vec!["sessions".into()],
                    },
                    &mut writer,
                );
            } else {
                tx.send(serde_json::from_str::<serde_json::Value>(&line).unwrap())
                    .unwrap();
                reply(&frame, ApiEvent::Ok, &mut writer);
            }
        }
    });
    let client = JcodeClient::connect_with(
        Box::new(PairTransport(ours)),
        ConnectOptions {
            request_timeout: Some(Duration::from_secs(5)),
            ensure_runtime: false,
            ..Default::default()
        },
    )
    .expect("connect");
    for env in [
        std::collections::HashMap::from([
            ("TOKEN".to_string(), "private-secret".to_string()),
            ("EMPTY".to_string(), String::new()),
        ]),
        std::collections::HashMap::new(),
    ] {
        client
            .set_session_env("session-1", env.clone())
            .expect("set env");
        let wire = rx.recv_timeout(Duration::from_secs(5)).expect("wire");
        assert_eq!(wire["req"], "set_session_env");
        assert_eq!(wire["session_id"], "session-1");
        assert_eq!(wire["env"], serde_json::to_value(env).unwrap());
    }
    drop(client);
    server.join().expect("server thread");
}

#[test]
fn ask_response_distinguishes_only_the_exact_stale_reply() {
    use jcode_sdk::{AskResponse, ErrorKind, api::ErrorCode};
    const STALE: &str =
        "The input request is no longer pending on this connection; your answer was not accepted";
    let client = fake_harness(|frame, writer| {
        let ApiRequest::AskResponse { request_id, .. } = &frame.request else {
            panic!("unexpected request: {:?}", frame.request);
        };
        let event = match request_id.as_str() {
            "live" => ApiEvent::Ok,
            "stale" => ApiEvent::Error {
                code: ErrorCode::Internal,
                message: STALE.into(),
            },
            _ => ApiEvent::Error {
                code: ErrorCode::Internal,
                message: format!("transport: {STALE}"),
            },
        };
        reply(frame, event, writer);
    });
    client
        .respond_to_ask("s1", "live", AskResponse::default())
        .unwrap();
    assert_eq!(
        client
            .respond_to_ask("s1", "stale", AskResponse::default())
            .unwrap_err()
            .kind,
        ErrorKind::AskNotPending,
    );
    assert_eq!(
        client
            .respond_to_ask("s1", "other", AskResponse::default())
            .unwrap_err()
            .kind,
        ErrorKind::Harness(ErrorCode::Internal),
    );
}

#[test]
fn set_session_env_rejects_correlated_error_then_accepts_valid_map() {
    let client = fake_harness(|frame, writer| {
        if let ApiRequest::SetSessionEnv { env, .. } = &frame.request {
            let event = if env.keys().any(|key| key.contains('=')) {
                ApiEvent::Error {
                    code: jcode_harness_api::ErrorCode::Internal,
                    message: "Invalid session environment".into(),
                }
            } else {
                ApiEvent::Ok
            };
            reply(frame, event, writer);
        }
    });
    let error = client
        .set_session_env(
            "session-1",
            std::collections::HashMap::from([("A=B".into(), "v".into())]),
        )
        .expect_err("invalid env must reject");
    assert!(matches!(
        error.kind,
        jcode_sdk::ErrorKind::Harness(jcode_harness_api::ErrorCode::Internal)
    ));
    client
        .set_session_env(
            "session-1",
            std::collections::HashMap::from([("VALID".into(), "v".into())]),
        )
        .expect("valid map after rejection");
}

#[path = "client_behavior/terminal_outcome.rs"]
mod terminal_outcome;

#[test]
fn tool_names_arrive_before_any_arguments_and_interleaved_inputs_keep_call_ids() {
    let (release, wait) = channel();
    let client = fake_harness(move |frame, writer| {
        if let ApiRequest::Ping = frame.request {
            reply(frame, ApiEvent::Pong, writer);
            for id in ["a", "b"] {
                push(
                    ApiEvent::ToolStart {
                        session_id: "mine".into(),
                        call_id: id.into(),
                        name: "bash".into(),
                    },
                    writer,
                );
            }
            // The SDK must deliver both names with the connection open and no
            // argument frame available. No transport EOF can mask buffering.
            wait.recv_timeout(Duration::from_secs(5))
                .expect("client observed names");
            for (id, delta) in [("b", "{\"command\":"), ("a", "{}"), ("b", "\"pwd\"}")] {
                push(
                    ApiEvent::ToolInputDelta {
                        session_id: "mine".into(),
                        call_id: id.into(),
                        delta: delta.into(),
                    },
                    writer,
                );
            }
        }
    });
    let events = client.events(Some("mine"));
    client.ping().unwrap();
    for id in ["a", "b"] {
        assert!(
            matches!(events.next_timeout(Duration::from_secs(5)), Some(ApiEvent::ToolStart { call_id, name, .. }) if call_id == id && name == "bash")
        );
    }
    release.send(()).unwrap();
    for (id, fragment) in [("b", "{\"command\":"), ("a", "{}"), ("b", "\"pwd\"}")] {
        assert!(
            matches!(events.next_timeout(Duration::from_secs(5)), Some(ApiEvent::ToolInputDelta { call_id, delta, .. }) if call_id == id && delta == fragment)
        );
    }
}

#[path = "client_behavior/additional_tests.rs"]
mod additional_the_handshake_reports_the_server_and_its_capabilities;
