use super::{ToolContext, ToolOutput};
use crate::protocol::{ApprovalChoice, AskKind, AskOption, AskQuestion, ToolApproval};
use crate::tool::interactive::{self, AskRequest};
use anyhow::{Context, Result, ensure};
use jcode_sdk::desktop_control::{
    COMPUTER_USE_TIMEOUT_SECS, ComputerConsent, ComputerConsentDecision, ComputerUseFrame,
    DESKTOP_CONTROL_VERSION, DesktopAction, DesktopRequest, DesktopResponse, DesktopTarget,
    endpoints, request,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::UnixStream;

pub(super) async fn execute(ctx: ToolContext, input: Value) -> Result<ToolOutput> {
    let ToolContext {
        session_id,
        tool_call_id,
        mut graceful_shutdown_signal,
        ..
    } = ctx;
    tokio::select! {
        biased;
        _ = async {
            match graceful_shutdown_signal.as_mut() {
                Some(signal) => signal.notified().await,
                None => std::future::pending().await,
            }
        } => Ok(failure("interrupted", "Computer use was cancelled. If an action had already started, its result is unknown.")),
        output = execute_for(&session_id, &tool_call_id, input) => output,
    }
}

async fn execute_for(session_id: &str, tool_call_id: &str, input: Value) -> Result<ToolOutput> {
    let session = session_id.to_owned();
    let selected = tokio::task::spawn_blocking(move || locate(endpoints()?, session)).await?;
    let (path, target) = match selected {
        Ok(route) => route,
        Err(error) => return Ok(failure("desktop_unavailable", &error.to_string())),
    };
    let response = tokio::time::timeout(
        Duration::from_secs(COMPUTER_USE_TIMEOUT_SECS + 5),
        send(&path, target, tool_call_id, input),
    )
    .await;
    match response {
        Ok(Ok(DesktopResponse::Ok { result })) => Ok(serde_json::from_value(result)?),
        Ok(Ok(DesktopResponse::Error { code, message })) => Ok(failure(&code, &message)),
        Ok(Err(error)) => Ok(failure("desktop_transport", &error.to_string())),
        Err(_) => Ok(failure(
            "desktop_timeout",
            "No response from the Desktop computer-use broker. If an action had already started, its result is unknown.",
        )),
    }
}

fn locate(paths: Vec<PathBuf>, session_id: String) -> Result<(PathBuf, DesktopTarget)> {
    let mut found = None;
    for path in paths {
        let Ok(DesktopResponse::Ok { result }) = request(
            &path,
            DesktopAction::ComputerTarget {
                session_id: session_id.clone(),
            },
            Duration::from_millis(500),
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
            "Computer use requires the session to be open in exactly one local Jcode Desktop window"
        );
        found = Some((path, target));
    }
    found.context("Open this session in a compatible local Jcode Desktop to use macOS computer use")
}

async fn send(
    path: &Path,
    target: DesktopTarget,
    tool_call_id: &str,
    input: Value,
) -> Result<DesktopResponse> {
    // Keep the connection in this future: cancellation closes it rather than
    // leaving a blocking client to execute after the agent turn is gone.
    let mut stream = UnixStream::connect(path)
        .await
        .context("connect to Desktop computer use")?;
    let session = target.session_id.clone();
    let (read, mut write) = stream.split();
    let mut reader = BufReader::new(read);
    let mut buffer = Vec::new();
    write_line(
        &mut write,
        &DesktopRequest {
            v: DESKTOP_CONTROL_VERSION,
            action: DesktopAction::ComputerUse { target, input },
        },
    )
    .await?;
    let consent = match read_frame(&mut reader, &mut buffer).await? {
        ComputerUseFrame::Consent { consent } => consent,
        ComputerUseFrame::Response(response) => return Ok(response),
    };
    let decision = tokio::select! {
        biased;
        response = read_frame(&mut reader, &mut buffer) => return final_response(response?),
        decision = approve(session, tool_call_id, consent) => decision,
    };
    write_line(&mut write, &decision).await?;
    final_response(read_frame(&mut reader, &mut buffer).await?)
}

fn final_response(frame: ComputerUseFrame) -> Result<DesktopResponse> {
    match frame {
        ComputerUseFrame::Response(response) => Ok(response),
        ComputerUseFrame::Consent { .. } => anyhow::bail!("repeated Desktop consent request"),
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

async fn approve(
    session: String,
    tool_call_id: &str,
    consent: ComputerConsent,
) -> ComputerConsentDecision {
    let response = interactive::ask(AskRequest {
        requester: session,
        call: format!("computer-use-{tool_call_id}"),
        questions: vec![question(consent)],
        kind: AskKind::ComputerUse,
        chain: Some(Vec::new()),
        direct: None,
        attach_wait: Some(Duration::ZERO),
        parks_turn: false,
    })
    .await;
    let Some(answers) = response.ok().and_then(|response| response.answers) else {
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
    async fn computer_use_timeout_withdraws_approval_from_every_client() {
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
                send(&socket, target, "timeout", json!({"action": "observe"})).await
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
            write_line(&mut stream, &DesktopResponse::Error {
                code: "desktop_timeout".into(), message: "Desktop computer use timed out".into(),
            }).await.unwrap();
            for (_, _, events) in &mut clients {
                assert!(matches!(events.recv().await,
                    Some(ServerEvent::AskClosed { request_id, closure: AskClosure::Withdrawn { .. }, .. })
                    if request_id == "ask-computer-use-timeout"));
            }
            assert!(matches!(operation.await.unwrap().unwrap(),
                DesktopResponse::Error { code, .. } if code == "desktop_timeout"));
        }).await.expect("isolated timeout exchange must finish");
    }
}
