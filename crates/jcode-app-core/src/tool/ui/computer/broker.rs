use super::{ToolContext, ToolOutput};
use crate::protocol::{ApprovalChoice, AskKind, AskOption, AskQuestion, AskResponse, ToolApproval};
use crate::tool::interactive::{self, AskRequest};
use anyhow::{Context, Result, ensure};
use jcode_sdk_core::desktop_control::{
    ComputerConsent, ComputerConsentDecision, ComputerUseFrame, DESKTOP_CONTROL_VERSION,
    DesktopAction, DesktopRequest, DesktopResponse, DesktopTarget, endpoints, request,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::UnixStream;

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(2);
const START_TIMEOUT: Duration = Duration::from_secs(4);
const CONSENT_TIMEOUT: Duration = Duration::from_secs(60);

struct Trace {
    session: String,
    call: String,
    action: String,
}

impl Trace {
    fn stage(&self, phase: &str, detail: impl std::fmt::Display) {
        crate::logging::info(&format!(
            "COMPUTER_USE phase={phase} session={} call={} action={:?} {detail}",
            self.session, self.call, self.action,
        ));
    }
}

pub(super) async fn execute(ctx: ToolContext, input: Value) -> Result<ToolOutput> {
    let ToolContext {
        session_id,
        tool_call_id,
        mut graceful_shutdown_signal,
        ..
    } = ctx;
    let trace = Trace {
        session: session_id,
        call: tool_call_id,
        action: input
            .get("action")
            .or_else(|| input.get("op"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .chars()
            .take(40)
            .collect(),
    };
    trace.stage("requested", "");
    let result = tokio::select! {
        biased;
        _ = async {
            match graceful_shutdown_signal.as_mut() {
                Some(signal) => signal.notified().await,
                None => std::future::pending().await,
            }
        } => failure("interrupted", "Computer use was cancelled. If an action had already started, its result is unknown."),
        output = execute_for(&trace, input) => output,
    };
    trace.stage(
        "result",
        format_args!(
            "outcome={}",
            result
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("ok")
        ),
    );
    Ok(result)
}

async fn execute_for(trace: &Trace, input: Value) -> ToolOutput {
    let session = trace.session.clone();
    let selected = tokio::time::timeout(
        DISCOVERY_TIMEOUT,
        tokio::task::spawn_blocking(move || locate(endpoints()?, session)),
    )
    .await;
    let (path, target) = match selected {
        Ok(Ok(Ok(route))) => route,
        Ok(Ok(Err(error))) => return failure("desktop_unavailable", &error.to_string()),
        _ => {
            return failure(
                "desktop_unavailable",
                "Could not identify a responsive Jcode Desktop on the Mac running this daemon. Open this session there and retry.",
            );
        }
    };
    trace.stage(
        "routed",
        format_args!("window={} endpoint={}", target.window_id, path.display()),
    );
    let (mut socket, frame) = match tokio::time::timeout(
        START_TIMEOUT,
        connect(&path, target, input),
    )
    .await
    {
        Ok(Ok(exchange)) => exchange,
        Ok(Err(error)) => {
            return failure(
                "desktop_transport",
                &format!(
                    "Could not communicate with Jcode Desktop on this Mac: {error}. Reopen the session in Desktop and retry."
                ),
            );
        }
        Err(_) => {
            return failure(
                "desktop_unavailable",
                "Jcode Desktop on this Mac did not acknowledge the request. Reopen this session in Desktop. If you requested an action, check its state before retrying.",
            );
        }
    };
    let frame = match frame {
        ComputerUseFrame::Consent { consent } => {
            match wait_for_consent(trace, &mut socket, consent).await {
                Ok(frame) => frame,
                Err(response) => return output(response),
            }
        }
        frame => frame,
    };
    match frame {
        ComputerUseFrame::Response(response) => output(response),
        ComputerUseFrame::Executing { .. } => {
            trace.stage("executing", "");
            let timeout = if trace.action == "wait_for" { 65 } else { 25 };
            match tokio::time::timeout(Duration::from_secs(timeout), final_response(&mut socket))
                .await
            {
                Ok(Ok(response)) => {
                    trace.stage("executed", "");
                    output(response)
                }
                Ok(Err(error)) => failure(
                    "desktop_transport",
                    &format!(
                        "Lost the Desktop response after execution started: {error}. Check the application's state before retrying."
                    ),
                ),
                Err(_) => failure(
                    "desktop_execution_timeout",
                    "Desktop started the action but did not return a result. Check the application's state before retrying.",
                ),
            }
        }
        ComputerUseFrame::Consent { .. } => failure(
            "desktop_protocol",
            "Desktop requested computer-use approval twice. Reopen the session or update Jcode and Jcode Desktop.",
        ),
    }
}

fn output(response: DesktopResponse) -> ToolOutput {
    match response {
        DesktopResponse::Ok { result } => serde_json::from_value(result)
            .unwrap_or_else(|_| failure("desktop_protocol", "Desktop returned an invalid computer-use result. Update both Jcode and Jcode Desktop.")),
        DesktopResponse::Error { code, message } if code == "transport" && message.contains("report_progress") => {
            failure("desktop_incompatible", "This Jcode Desktop is too old for the computer-use protocol. Update both Jcode and Jcode Desktop on the Mac running the daemon.")
        }
        DesktopResponse::Error { code, message } => failure(&code, &message),
    }
}

fn locate(paths: Vec<PathBuf>, session_id: String) -> Result<(PathBuf, DesktopTarget)> {
    let deadline = Instant::now() + DISCOVERY_TIMEOUT;
    let mut found = None;
    for path in paths {
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(
            !remaining.is_zero(),
            "Local Desktop discovery did not finish. Close stale Desktop windows and retry."
        );
        let Ok(DesktopResponse::Ok { result }) = request(
            &path,
            DesktopAction::ComputerTarget {
                session_id: session_id.clone(),
            },
            remaining.min(Duration::from_millis(500)),
        ) else {
            continue;
        };
        let Ok(target) = serde_json::from_value::<DesktopTarget>(result) else {
            continue;
        };
        if target.session_id != session_id {
            continue;
        }
        ensure!(
            found.is_none(),
            "This session is open in multiple Jcode Desktop windows on the Mac running the daemon. Close the duplicate local windows and retry. Paired viewers can stay open."
        );
        found = Some((path, target));
    }
    found.context("No compatible Jcode Desktop can serve this session on the Mac running the daemon. Open this session in Jcode Desktop on that Mac. A paired viewer cannot execute computer use there.")
}

async fn connect(
    path: &Path,
    target: DesktopTarget,
    input: Value,
) -> Result<(BufReader<UnixStream>, ComputerUseFrame)> {
    let stream = UnixStream::connect(path)
        .await
        .context("connect to Desktop computer use")?;
    let mut socket = BufReader::new(stream);
    write_line(
        &mut socket,
        &DesktopRequest {
            v: DESKTOP_CONTROL_VERSION,
            action: DesktopAction::ComputerUse {
                target,
                input,
                report_progress: true,
            },
        },
    )
    .await?;
    let frame = read_frame(&mut socket, &mut Vec::new()).await?;
    Ok((socket, frame))
}

async fn final_response(socket: &mut BufReader<UnixStream>) -> Result<DesktopResponse> {
    match read_frame(socket, &mut Vec::new()).await? {
        ComputerUseFrame::Response(response) => Ok(response),
        _ => anyhow::bail!("expected final Desktop computer-use response"),
    }
}

async fn write_line(writer: &mut (impl AsyncWrite + Unpin), value: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    Ok(())
}

async fn read_frame(
    reader: &mut (impl AsyncBufRead + Unpin),
    buffer: &mut Vec<u8>,
) -> Result<ComputerUseFrame> {
    const LIMIT: usize = 8 * 1024 * 1024;
    reader
        .take((LIMIT - buffer.len()) as u64)
        .read_until(b'\n', buffer)
        .await?;
    ensure!(
        buffer.ends_with(b"\n"),
        "incomplete Desktop computer-use response"
    );
    let frame = serde_json::from_slice(buffer)?;
    buffer.clear();
    Ok(frame)
}

async fn wait_for_consent(
    trace: &Trace,
    socket: &mut BufReader<UnixStream>,
    consent: ComputerConsent,
) -> Result<ComputerUseFrame, DesktopResponse> {
    let error = |code: &str, message: String| DesktopResponse::Error {
        code: code.into(),
        message,
    };
    let mac = consent.mac.clone();
    let call = format!("computer-use-{}", trace.call);
    let request_id = format!("ask-{call}");
    let response = tokio::time::timeout(
        START_TIMEOUT,
        interactive::present_ask(AskRequest {
            requester: trace.session.clone(),
            call,
            questions: vec![question(consent)],
            kind: AskKind::ComputerUse,
            chain: Some(Vec::new()),
            direct: None,
            attach_wait: Some(Duration::ZERO),
            parks_turn: false,
        }),
    )
    .await;
    let waiter = match response {
        Ok(Ok(waiter)) => waiter,
        Ok(Err(cause)) => {
            return Err(error(
                "consent_unavailable",
                format!(
                    "Could not show the Computer use approval for {mac}: {cause}. Open the session in Jcode Desktop and retry."
                ),
            ));
        }
        Err(_) => {
            return Err(error(
                "consent_unavailable",
                format!(
                    "Jcode could not open the Computer use approval for {mac}. Reopen the session and retry."
                ),
            ));
        }
    };
    trace.stage(
        "consent_asked",
        format_args!(
            "request_id={request_id} mac={mac:?} wait_secs={}",
            CONSENT_TIMEOUT.as_secs()
        ),
    );
    let mut buffer = Vec::new();
    let activity = crate::turn_activity::global();
    let parked = activity.wait_for_ask(&trace.session, &trace.call, waiter);
    let answer = tokio::select! {
        biased;
        frame = read_frame(socket, &mut buffer) => {
            return match frame {
                Ok(ComputerUseFrame::Response(response @ DesktopResponse::Error { .. })) => {
                    Err(response)
                }
                _ => Err(error("desktop_unavailable", format!(
                    "Jcode Desktop on {mac} stopped waiting for approval. Reopen the session there and retry. No action was taken."
                ))),
            };
        }
        answer = tokio::time::timeout(CONSENT_TIMEOUT, parked) => answer,
    };
    let decision = match answer {
        Ok(Ok(answer)) => consent_decision(answer),
        Ok(Err(failure)) => {
            return Err(error(
                "consent_withdrawn",
                format!(
                    "Computer use approval for {mac} ended before a decision: {failure}. No action was taken."
                ),
            ));
        }
        Err(_) => {
            return Err(error(
                "consent_timeout",
                format!(
                    "Computer use approval for {mac} did not complete within {} seconds. The card closed and no action was taken. Retry to ask again.",
                    CONSENT_TIMEOUT.as_secs()
                ),
            ));
        }
    };
    trace.stage("consent_answered", format_args!("decision={decision:?}"));
    match tokio::time::timeout(START_TIMEOUT, async {
        write_line(socket, &decision).await?;
        read_frame(socket, &mut buffer).await
    })
    .await
    {
        Ok(Ok(frame)) => Ok(frame),
        _ => Err(error(
            "desktop_unavailable",
            format!(
                "Jcode Desktop on {mac} did not acknowledge the approval. If you approved an action, check its state before retrying."
            ),
        )),
    }
}

fn consent_decision(response: AskResponse) -> ComputerConsentDecision {
    let Some(answers) = response.answers else {
        return ComputerConsentDecision::NotNow;
    };
    match answers.as_slice() {
        [answer] if answer.other.is_none() => match answer.selected.as_slice() {
            [label] => match ApprovalChoice::from_label(label) {
                Some(ApprovalChoice::AllowForSession) => ComputerConsentDecision::AllowForSession,
                Some(ApprovalChoice::Deny) => ComputerConsentDecision::Deny,
                _ => ComputerConsentDecision::NotNow,
            },
            _ => ComputerConsentDecision::NotNow,
        },
        _ => ComputerConsentDecision::NotNow,
    }
}

fn question(ComputerConsent { mac, session_name }: ComputerConsent) -> AskQuestion {
    const REASON: &str = "The agent can share screen contents with the model and use the keyboard, pointer, and clipboard.";
    let choices = vec![
        ApprovalChoice::NotNow,
        ApprovalChoice::Deny,
        ApprovalChoice::AllowForSession,
    ];
    AskQuestion {
        question: format!("Allow computer use on {mac} for {session_name}? {REASON}"),
        header: Some("Computer use approval".into()),
        options: choices
            .iter()
            .map(|choice| AskOption {
                label: choice.label().into(),
                description: None,
            })
            .collect(),
        multi_select: false,
        allow_other: false,
        approval: Some(ToolApproval {
            server: mac,
            tool: "computer use".into(),
            arguments: json!({"Session": session_name, "Reason": REASON}),
            worker: None,
            choices,
        }),
    }
}

fn failure(reason: &str, message: &str) -> ToolOutput {
    ToolOutput::new(json!({"reason": reason, "message": message}).to_string())
        .with_metadata(json!({"reason": reason}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{AskClosure, ServerEvent};
    use tokio::{net::UnixListener, sync::mpsc};

    #[tokio::test]
    async fn computer_use_withdraws_if_desktop_disconnects_while_waiting() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let dir = tempfile::tempdir_in("/tmp").unwrap();
            let socket = dir.path().join("desktop.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let session_id = "computer-test-timeout";
            let target = DesktopTarget {
                session_id: session_id.into(),
                window_id: "desktop-fixture".into(),
            };
            let clients = ["desktop", "paired"].map(|name| {
                let (stdin, requests) = mpsc::unbounded_channel();
                let (events, rx) = mpsc::unbounded_channel();
                let attachment = interactive::attach_connection(session_id, stdin, false, name.into(), Some(events));
                (attachment, requests, rx)
            });
            let operation = tokio::spawn(async move {
                let (mut socket, frame) = connect(&socket, target, json!({"action": "observe"})).await.unwrap();
                let ComputerUseFrame::Consent { consent } = frame else { panic!("expected challenge") };
                let trace = Trace { session: session_id.into(), call: "timeout".into(), action: "observe".into() };
                wait_for_consent(&trace, &mut socket, consent).await
            });
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = String::new();
            BufReader::new(&mut stream).read_line(&mut request).await.unwrap();
            assert!(matches!(serde_json::from_str::<DesktopRequest>(&request).unwrap().action,
                             DesktopAction::ComputerUse { .. }));
            write_line(&mut stream, &ComputerUseFrame::Consent {
                consent: ComputerConsent { mac: "Fixture Mac".into(), session_name: "Consent test".into() },
            }).await.unwrap();
            let mut clients = clients;
            for (_, _, events) in &mut clients {
                let Some(ServerEvent::AskUserRequest { request_id, revision: Some(0), kind: AskKind::ComputerUse, .. }) = events.recv().await else {
                    panic!("expected a live consent card");
                };
                assert_eq!(request_id, "ask-computer-use-timeout");
            }
            assert!(!interactive::answer_with_text(session_id, "Allow for this session", vec![]));
            assert!(!operation.is_finished());
            drop(stream);
            for (_, _, events) in &mut clients {
                assert!(matches!(events.recv().await,
                    Some(ServerEvent::AskClosed { request_id, closure: AskClosure::Withdrawn { .. }, .. })
                    if request_id == "ask-computer-use-timeout"));
            }
            assert!(matches!(operation.await.unwrap(), Err(DesktopResponse::Error { code, .. }) if code == "desktop_unavailable"));
        }).await.expect("isolated timeout exchange must finish");
    }
}
