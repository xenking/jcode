use super::ToolOutput;
use jcode_session_types::{
    CodemodeCall, CodemodeCallStatus, CodemodeDirection, CodemodeStatus, CodemodeSubject,
    CodemodeSummary,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Instant;

const MAX_CALLS: usize = 40;
const METADATA_KEY: &str = "codemode";

/// Arguments a standalone row is titled by when the call has no intent, in
/// the order a client prefers them.
const SUBJECT_KEYS: &[&str] = &["command", "query", "file_path", "path", "pattern", "url"];

#[derive(Default)]
pub(super) struct CallLedger {
    ledger: Mutex<Ledger>,
    /// Session and parent call that live snapshots are published for.
    live: Option<(String, String)>,
}

#[derive(Default)]
struct Ledger {
    calls: BTreeMap<usize, (Instant, CodemodeCall)>,
    omitted: usize,
}

impl CallLedger {
    /// A ledger that publishes a snapshot of its calls on every change, so a
    /// client can show inner calls while the parent call `tool_call_id` runs,
    /// including after it moved to the background.
    pub(super) fn live(session_id: &str, tool_call_id: &str) -> Self {
        Self {
            ledger: Mutex::default(),
            live: Some((session_id.to_owned(), tool_call_id.to_owned())),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Ledger> {
        self.ledger.lock().expect("codemode ledger lock")
    }

    /// Calls so far, unfinished ones as `Running`.
    pub(super) fn snapshot(&self) -> CodemodeSummary {
        let ledger = self.lock();
        CodemodeSummary {
            status: CodemodeStatus::Success,
            calls: ledger
                .calls
                .values()
                .map(|(started, call)| {
                    let mut call = call.clone();
                    if call.status == CodemodeCallStatus::Interrupted {
                        call.status = CodemodeCallStatus::Running;
                        call.duration_ms = started.elapsed().as_millis() as u64;
                    }
                    call
                })
                .collect(),
            calls_omitted: ledger.omitted,
            report_body_bytes: None,
        }
    }

    fn publish(&self) {
        if self.live.is_some() {
            self.send(self.snapshot());
        }
    }

    fn send(&self, summary: CodemodeSummary) {
        let Some((session_id, tool_call_id)) = &self.live else {
            return;
        };
        crate::bus::Bus::global().publish(crate::bus::BusEvent::ToolReceipts(
            crate::bus::ToolReceipts {
                session_id: session_id.clone(),
                tool_call_id: tool_call_id.clone(),
                summary,
            },
        ));
    }

    pub(super) fn dispatched(
        &self,
        seq: usize,
        name: &str,
        input: &Value,
        session: &str,
        started: Instant,
        builtin: bool,
    ) {
        if self.record_dispatch(seq, name, input, session, started, builtin) {
            self.publish();
        }
    }

    fn record_dispatch(
        &self,
        seq: usize,
        name: &str,
        input: &Value,
        session: &str,
        started: Instant,
        builtin: bool,
    ) -> bool {
        let mut ledger = self.lock();
        if ledger.calls.len() == MAX_CALLS {
            ledger.omitted += 1;
            if ledger
                .calls
                .last_key_value()
                .is_some_and(|(last, _)| seq > *last)
            {
                return true;
            }
            ledger.calls.pop_last();
        }

        let text = |key: &str| input.get(key).and_then(Value::as_str);
        let mut call = CodemodeCall {
            tool: safe_tool_name(name).to_string(),
            action: text("action")
                .filter(|action| {
                    !action.is_empty()
                        && action.len() <= 48
                        && action
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                })
                .map(str::to_owned),
            actor: None,
            target: None,
            direction: None,
            external: false,
            status: CodemodeCallStatus::Interrupted,
            duration_ms: 0,
            preview: (name == "bash").then(|| command_head(input)).flatten(),
            diagnostic: None,
            intent: text("intent").and_then(message_preview),
            subject: SUBJECT_KEYS.iter().find_map(|&key| {
                Some(CodemodeSubject {
                    key: key.to_owned(),
                    value: text(key).and_then(message_preview)?,
                })
            }),
            started_at_ms: Some(chrono::Utc::now().timestamp_millis()),
        };
        if builtin && name == "swarm" {
            let raw = input["action"]
                .as_str()
                .filter(|s| s.len() <= 48)
                .unwrap_or_default();
            let action = super::communicate::canonical_swarm_action(raw);
            let to = |key: &str| input[key].as_str();
            let recipient = || to("to_session").or_else(|| to("target_session"));
            let peer = || to("target_session").or_else(|| to("to_session"));
            let direct = || recipient().and_then(peer_name);
            let (target, direction) = match action {
                "message" if to("to_swarm").is_some_and(|s| !s.trim().is_empty()) => (
                    direct().or(Some("swarm")),
                    Some(CodemodeDirection::Outbound),
                ),
                "message" if recipient().is_some() => (direct(), Some(CodemodeDirection::Outbound)),
                "message" if to("channel").is_some() => {
                    (Some("channel"), Some(CodemodeDirection::Outbound))
                }
                "message" | "broadcast" => (Some("swarm"), Some(CodemodeDirection::Outbound)),
                "channel" => (Some("channel"), Some(CodemodeDirection::Outbound)),
                "spawn" => (Some("worker"), None),
                "status" | "summary" | "focus" | "stop" | "resume" | "retry" | "wake" | "start"
                | "start_task" | "replace" | "reassign" | "assign_task" | "assign_role"
                | "assign_next" => (peer().and_then(peer_name), None),
                _ => (None, None),
            };
            call.action = super::communicate::display_swarm_action(action).map(str::to_owned);
            call.actor = peer_name(session).map(str::to_owned);
            call.target = target.map(str::to_owned);
            call.direction = direction;
        }
        ledger.calls.insert(seq, (started, call));
        true
    }

    pub(super) fn finished(
        &self,
        seq: usize,
        latency_ms: u64,
        input: &Value,
        result: &anyhow::Result<ToolOutput>,
    ) {
        if self.record_finish(seq, latency_ms, input, result) {
            self.publish();
        }
    }

    fn record_finish(
        &self,
        seq: usize,
        latency_ms: u64,
        input: &Value,
        result: &anyhow::Result<ToolOutput>,
    ) -> bool {
        let mut ledger = self.lock();
        let Some((_, call)) = ledger.calls.get_mut(&seq) else {
            return false;
        };
        call.duration_ms = latency_ms;
        match result {
            Ok(output)
                if output
                    .metadata
                    .as_ref()
                    .is_some_and(|meta| meta["mcp_is_error"] == true) =>
            {
                call.status = CodemodeCallStatus::Error;
            }
            Ok(output) => {
                call.status = CodemodeCallStatus::Success;
                if call.action.as_deref() == Some("message") {
                    call.preview = input["message"].as_str().and_then(message_preview);
                    if let Some(target) = output
                        .metadata
                        .as_ref()
                        .and_then(|meta| meta["external_dm_target"].as_str())
                    {
                        call.external = true;
                        call.target = peer_name(target).map(str::to_owned);
                    }
                }
            }
            Err(error) => {
                call.status = CodemodeCallStatus::Error;
                call.diagnostic = Some(safe_diagnostic(error).to_string());
            }
        }
        if call.action.as_deref() == Some("spawn")
            && let Ok(output) = result
            && let Some(name) = output
                .metadata
                .as_ref()
                .and_then(|meta| meta["session_id"].as_str())
                .and_then(peer_name)
        {
            call.target = Some(name.to_string());
        }
        true
    }

    pub(super) fn summary(&self, status: CodemodeStatus) -> CodemodeSummary {
        let mut ledger = self.lock();
        let calls = std::mem::take(&mut ledger.calls)
            .into_values()
            .map(|(started, mut call)| {
                if call.status == CodemodeCallStatus::Interrupted {
                    call.duration_ms = started.elapsed().as_millis() as u64;
                }
                call
            })
            .collect();
        let summary = CodemodeSummary {
            status,
            calls,
            calls_omitted: ledger.omitted,
            report_body_bytes: None,
        };
        drop(ledger);
        // The last live snapshot must not leave finished calls `running`, also
        // when the parent call already moved to the background.
        self.send(summary.clone());
        summary
    }
}

fn command_head(input: &Value) -> Option<String> {
    let word = input.get("command")?.as_str()?.split_whitespace().next()?;
    let executable = word.rsplit('/').next()?;
    if executable.is_empty()
        || executable.len() > 32
        || !executable
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'.' | b'_' | b'-'))
    {
        return None;
    }
    Some(executable.to_owned())
}

fn message_preview(message: &str) -> Option<String> {
    const MAX_REDACTION_BYTES: usize = 4096;
    const MAX_PREVIEW_BYTES: usize = 160;
    if message.len() > MAX_REDACTION_BYTES {
        return None;
    }
    let visible: String = message
        .chars()
        .filter(|&ch| {
            (ch.is_whitespace() || !ch.is_control())
                && !matches!(ch, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
        })
        .collect();
    let redacted = crate::message::redact_preview_secrets(&visible);
    let line = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        None
    } else if line.len() <= MAX_PREVIEW_BYTES {
        Some(line)
    } else {
        let cut = crate::util::truncate_str(&line, MAX_PREVIEW_BYTES - '…'.len_utf8());
        Some(format!("{cut}…"))
    }
}

fn safe_diagnostic(error: &anyhow::Error) -> &'static str {
    use std::io::ErrorKind;
    for source in error.chain() {
        if let Some(refusal) = source.downcast_ref::<super::mcp_approval::Refusal>() {
            return refusal.category;
        }
        if let Some(error) = source.downcast_ref::<std::io::Error>() {
            return match error.kind() {
                ErrorKind::PermissionDenied => "Permission denied",
                ErrorKind::NotFound => "Resource not found",
                ErrorKind::TimedOut => "Tool timed out",
                ErrorKind::ConnectionRefused => "Connection refused",
                _ => "Tool I/O failed",
            };
        }
        if source.downcast_ref::<serde_json::Error>().is_some() {
            return "Invalid JSON data";
        }
    }
    "Tool execution failed"
}

fn safe_tool_name(name: &str) -> &str {
    if !name.is_empty()
        && name.len() <= 96
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        name
    } else {
        "tool"
    }
}

fn peer_name(value: &str) -> Option<&str> {
    if value.len() > 128 {
        return None;
    }
    let name = if jcode_core::id::is_generated_session_id(value) {
        jcode_core::id::extract_session_name(value)?
    } else {
        value
    };
    jcode_core::id::is_memorable_session_name(name).then_some(name)
}

pub(super) fn attach(output: ToolOutput, summary: CodemodeSummary) -> ToolOutput {
    output.with_metadata(serde_json::json!({METADATA_KEY: summary}))
}

pub(crate) fn output_summary(name: &str, output: &ToolOutput) -> Option<Box<CodemodeSummary>> {
    // Existing clients call this wire slot `codemode`. The enclosing tool
    // name distinguishes which executor produced these display-only receipts.
    if !matches!(name.trim_start_matches("functions."), "codemode" | "batch") {
        return None;
    }
    let summary = output.metadata.as_ref()?.get(METADATA_KEY)?;
    serde::Deserialize::deserialize(summary).ok()
}

pub(crate) fn clear_report_boundary(metadata: &mut Option<Value>) {
    if let Some(meta) = metadata
        .as_mut()
        .and_then(|meta| meta.get_mut(METADATA_KEY))
        && let Some(meta) = meta.as_object_mut()
    {
        meta.remove("report_body_bytes");
    }
}

#[derive(Debug)]
pub(super) struct StoreError {
    pub error: anyhow::Error,
    pub summary: CodemodeSummary,
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.error, formatter)
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.error.source()
    }
}

pub(crate) fn error_summary(error: &anyhow::Error) -> Option<Box<CodemodeSummary>> {
    Some(Box::new(
        error.downcast_ref::<StoreError>()?.summary.clone(),
    ))
}

#[test]
fn bounded_ledger_keeps_invocation_order_even_when_dispatch_is_reversed() {
    let ledger = CallLedger::default();
    let started = Instant::now();
    for seq in (1..=MAX_CALLS + 11).rev() {
        ledger.dispatched(
            seq,
            &format!("tool_{seq}"),
            &Value::Null,
            "",
            started,
            false,
        );
        if seq != 2 {
            ledger.finished(
                seq,
                seq as u64,
                &Value::Null,
                &Ok(ToolOutput::new("not retained")),
            );
        }
    }
    let summary = ledger.summary(CodemodeStatus::Error);
    assert_eq!(summary.calls_omitted, 11);
    assert_eq!(summary.calls.len(), MAX_CALLS);
    assert_eq!(summary.calls[1].status, CodemodeCallStatus::Interrupted);
    for (index, call) in summary.calls.iter().enumerate() {
        assert_eq!(call.tool, format!("tool_{}", index + 1));
    }
}

#[test]
fn message_preview_is_bounded_utf8_single_line_and_redacted() {
    let message = format!(
        "Έλεγχος\u{202e}\n password=fixture-credential {}",
        "λπ".repeat(200)
    );
    let preview = message_preview(&message).unwrap();
    assert!(preview.starts_with("Έλεγχος password=[REDACTED_SECRET] "));
    assert!(preview.ends_with('…'));
    assert!(preview.len() <= 160);
    assert!(!preview.contains("fixture-credential"));
    assert!(!preview.contains('\n'));
    assert!(message_preview(&"λπ".repeat(1200)).is_none());
}

#[test]
fn receipts_title_inner_calls_like_direct_calls() {
    let ledger = CallLedger::default();
    let now = Instant::now();
    let calls = [
        (
            "bash",
            serde_json::json!({"intent": "Write the notes\nfile", "command": "export password=fixture-credential; printf a > notes.txt"}),
        ),
        ("read", serde_json::json!({"file_path": "notes.txt"})),
        (
            "memory",
            serde_json::json!({"action": "list", "intent": "List memories"}),
        ),
        ("todo", serde_json::json!({"add": [{"name": "x"}]})),
    ];
    for (seq, (name, input)) in calls.iter().enumerate() {
        ledger.dispatched(seq, name, input, "", now, true);
    }
    let summary = ledger.summary(CodemodeStatus::Success);
    let [bash, read, memory, todo] = &summary.calls[..] else {
        panic!("four receipts")
    };
    assert_eq!(bash.intent.as_deref(), Some("Write the notes file"));
    let command = bash.subject.as_ref().unwrap();
    assert_eq!(command.key, "command");
    assert!(command.value.ends_with("printf a > notes.txt"));
    assert!(!command.value.contains("fixture-credential"));
    assert_eq!(bash.preview.as_deref(), Some("export"));
    assert_eq!(read.intent, None);
    assert_eq!(
        read.subject,
        Some(CodemodeSubject {
            key: "file_path".into(),
            value: "notes.txt".into()
        })
    );
    assert_eq!(memory.action.as_deref(), Some("list"));
    assert_eq!(memory.intent.as_deref(), Some("List memories"));
    assert_eq!((todo.intent.as_ref(), todo.subject.as_ref()), (None, None));
    assert!(
        summary
            .calls
            .iter()
            .all(|call| call.started_at_ms.is_some())
    );
}

#[tokio::test]
async fn a_live_ledger_publishes_each_inner_call_as_it_starts_and_finishes() {
    let mut bus = crate::bus::Bus::global().subscribe();
    let call_id = "live-ledger-parent";
    let ledger = CallLedger::live("live-ledger-session", call_id);
    let input = serde_json::json!({"intent": "Slow step", "command": "sleep 25"});
    ledger.dispatched(1, "bash", &input, "", Instant::now(), true);
    ledger.finished(1, 7, &input, &Ok(ToolOutput::new("ok")));
    ledger.dispatched(2, "bash", &input, "", Instant::now(), true);
    ledger.summary(CodemodeStatus::Success);

    let mut seen = Vec::new();
    while seen.len() < 4 {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), bus.recv())
            .await
            .expect("receipt snapshot")
            .expect("bus open");
        if let crate::bus::BusEvent::ToolReceipts(receipts) = event
            && receipts.tool_call_id == call_id
        {
            assert_eq!(receipts.session_id, "live-ledger-session");
            seen.push(
                receipts
                    .summary
                    .calls
                    .iter()
                    .map(|call| (call.intent.clone().unwrap(), call.status))
                    .collect::<Vec<_>>(),
            );
        }
    }
    use CodemodeCallStatus::{Interrupted, Running, Success};
    let step = || "Slow step".to_owned();
    assert_eq!(
        seen,
        [
            vec![(step(), Running)],
            vec![(step(), Success)],
            vec![(step(), Success), (step(), Running)],
            vec![(step(), Success), (step(), Interrupted)],
        ]
    );
}
