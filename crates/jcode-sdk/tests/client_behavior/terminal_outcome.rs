use super::*;

#[test]
fn waiting_for_acceptance_ignores_a_late_error_from_another_request() {
    let client = fake_harness(|frame, writer| {
        if matches!(frame.request, ApiRequest::SendMessage { .. }) {
            let late = ServerFrame {
                v: API_VERSION_MAJOR,
                reply_to: Some(frame.id + 2),
                event: ApiEvent::Error {
                    code: jcode_harness_api::ErrorCode::InvalidRequest,
                    message: "stale history".into(),
                },
            };
            write_frame(&mut &mut *writer, &late).unwrap();
            push(
                ApiEvent::MessageAccepted {
                    session_id: "s1".into(),
                },
                writer,
            );
        }
    });
    client
        .send_message("s1", "only once", vec![], Some(Duration::from_secs(1)))
        .unwrap();
}

#[test]
fn waiting_for_acceptance_rejects_foreign_ack_timeout_and_explicit_error() {
    use jcode_harness_api::ErrorCode;
    use jcode_sdk::ErrorKind;
    let client = fake_harness(|frame, writer| {
        if let ApiRequest::SendMessage { content, .. } = &frame.request {
            if content == "denied" {
                push(
                    ApiEvent::Error {
                        code: ErrorCode::PermissionDenied,
                        message: "not allowed".into(),
                    },
                    writer,
                );
            } else {
                push(
                    ApiEvent::MessageAccepted {
                        session_id: "another".into(),
                    },
                    writer,
                );
            }
        }
    });
    let missing = client
        .send_message("s1", "check", vec![], Some(Duration::from_millis(100)))
        .unwrap_err();
    assert_eq!(missing.kind, ErrorKind::Timeout);
    let refused = client
        .send_message("s1", "denied", vec![], Some(Duration::from_secs(1)))
        .unwrap_err();
    assert_eq!(
        refused.kind,
        ErrorKind::Harness(ErrorCode::PermissionDenied)
    );
    client.send_message("s1", "async", vec![], None).unwrap();
}

#[test]
fn run_retains_abnormal_stop_and_filters_other_sessions() {
    use jcode_sdk::TurnStopReason;
    let client = fake_harness(|frame, writer| {
        if let ApiRequest::SendMessage { session_id, .. } = &frame.request {
            push(
                ApiEvent::MessageAccepted {
                    session_id: session_id.clone(),
                },
                writer,
            );
            push(
                ApiEvent::TurnStopped {
                    session_id: "other".into(),
                    reason: TurnStopReason::Crash,
                    message: "Other session crashed".into(),
                    provider_stop_reason: None,
                },
                writer,
            );
            push(
                ApiEvent::TurnStopped {
                    session_id: session_id.clone(),
                    reason: TurnStopReason::Interrupted,
                    message: "Cancelled by the user".into(),
                    provider_stop_reason: None,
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
        }
    });
    let result = client.run("s1", "hello", Default::default()).unwrap();
    assert_eq!(result.stop_reason, Some(TurnStopReason::Interrupted));
    assert_eq!(
        result.stop_message.as_deref(),
        Some("Cancelled by the user")
    );
}

#[test]
fn failure_callback_receives_structured_stop_before_error() {
    use jcode_sdk::{RunOptions, TurnStopReason};
    let client = fake_harness(|frame, writer| {
        if let ApiRequest::SendMessage { session_id, .. } = &frame.request {
            push(
                ApiEvent::MessageAccepted {
                    session_id: session_id.clone(),
                },
                writer,
            );
            push(
                ApiEvent::TurnStopped {
                    session_id: session_id.clone(),
                    reason: TurnStopReason::Crash,
                    message: "Caught runtime panic".into(),
                    provider_stop_reason: None,
                },
                writer,
            );
            push(
                ApiEvent::Error {
                    code: jcode_harness_api::ErrorCode::Internal,
                    message: "Caught runtime panic".into(),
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
        }
    });
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let received = events.clone();
    let result = client.run(
        "s1",
        "hello",
        RunOptions {
            on_event: Some(Box::new(move |event| {
                received.lock().unwrap().push(event.clone())
            })),
            ..Default::default()
        },
    );
    assert!(result.is_err());
    let events = events.lock().unwrap();
    let stop = events
        .iter()
        .position(|event| {
            matches!(
                event,
                ApiEvent::TurnStopped {
                    reason: TurnStopReason::Crash,
                    ..
                }
            )
        })
        .unwrap();
    let error = events
        .iter()
        .position(|event| matches!(event, ApiEvent::Error { .. }))
        .unwrap();
    assert!(stop < error);
}
