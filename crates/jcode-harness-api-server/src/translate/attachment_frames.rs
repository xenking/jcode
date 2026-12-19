use super::*;

#[test]
fn history_tool_preserves_duration() {
    let row = serde_json::json!({"role":"tool", "timestamp_ms": 20000,
        "tool_duration_ms": 7000, "tool_data":{"id":"call", "name":"bash", "input":{}}});
    let tool = BridgeState::history_tool(&row).unwrap();
    let encoded = serde_json::to_value(tool).unwrap();
    assert_eq!(encoded["duration_ms"], 7000);
}

#[test]
fn history_tool_preserves_ask_receipt() {
    let row = serde_json::json!({"role":"tool", "ask_receipt":true,
        "tool_data":{"id":"wait", "name":"ask", "input":{"action":"wait"}}});
    let tool = BridgeState::history_tool(&row).unwrap();
    assert_eq!(serde_json::to_value(tool).unwrap()["ask_receipt"], true);
}

impl BridgeState {
    /// Translate one legacy rendered history row, preserving its stable row id.
    pub(super) fn history_message(m: &Value) -> HistoryMessage {
        let content = m["content"].as_str().unwrap_or("");
        HistoryMessage {
            id: m["id"].as_str().map(str::to_string),
            attachments: serde_json::from_value(m["attachments"].clone()).unwrap_or_else(|error| {
                diag!("harness optional attachment metadata invalid: {error}");
                Vec::new()
            }),
            // Statistics were optional in older daemon history. Malformed
            // optional display metadata must not discard the transcript.
            response_stats: usage::response_stats(&m["response_stats"]),
            timestamp_ms: m["timestamp_ms"].as_i64(),
            author: serde_json::from_value(m["author"].clone()).unwrap_or(None),
            role: transcript::history_role(m["role"].as_str().unwrap_or(""), content).to_owned(),
            content: content.to_owned(),
            tool: Self::history_tool(m),
            ask: Self::history_client_ask(m),
            memory: Self::memory_display(m),
        }
    }

    pub(super) fn memory_injected_frame(session_id: String, event: &Value) -> Vec<ServerFrame> {
        // Same contract as the compaction divider: the label and the
        // detail are composed by one shared formatter, and the daemon
        // stores the identical row, so a reload cannot disagree with
        // what this live event said was recalled.
        let count = event["count"].as_u64().unwrap_or(0) as usize;
        let display = event["display_prompt"].as_str().map(str::to_string);
        let display = display.unwrap_or_else(|| {
            let prompt = event["prompt"].as_str().unwrap_or("");
            if prompt.trim().is_empty() {
                // The daemon stores this placeholder for an empty
                // payload; use it so the live row matches the reloaded
                // one even when nothing was recalled.
                "# Memory\n\n## Notes\n1. (empty injection payload)".to_string()
            } else {
                prompt.to_string()
            }
        });
        vec![ServerFrame::event(ApiEvent::MemoryInjected {
            session_id,
            count,
            content: jcode_session_types::memory_injection_content(count, &display),
            memory: Self::memory_display(event),
        })]
    }

    /// The last `limit` messages of a session, read from its stored record.
    ///
    /// Content blocks are flattened to their text, which is what a preview
    /// wants: a reader glancing at another session needs the words, not the
    /// tool-call structure around them.
    pub(super) fn stored_tail(session_id: &str, limit: usize) -> Vec<HistoryMessage> {
        let Some(path) = Self::session_record_path(session_id) else {
            return vec![];
        };
        let limit = limit.min(128);
        if limit == 0 {
            return vec![];
        }
        let Ok(snapshot) = std::fs::File::open(&path) else {
            return vec![];
        };
        let Ok(value) = serde_json::from_reader::<_, Value>(std::io::BufReader::new(snapshot))
        else {
            return vec![];
        };
        let mut tail = std::collections::VecDeque::with_capacity(limit);
        let mut seen = std::collections::HashSet::new();
        let mut append = |message: &Value| {
            let Some(role @ ("assistant" | "user")) = message["role"].as_str() else {
                return;
            };
            let stored_role = StoredDisplayRole::deserialize(&message["display_role"]);
            if stored_role.as_ref().is_ok_and(|kind| kind.is_context()) {
                return;
            }
            if let Some(id) = message["id"].as_str()
                && !seen.insert(id.to_owned())
            {
                return;
            }
            let content = message["attachment_data"]["display_content"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| flatten_content(&message["content"]));
            let role = if role == "user" {
                if let Ok(kind) = stored_role {
                    kind.rendered_role()
                } else {
                    message["display_role"]
                        .as_str()
                        .unwrap_or_else(|| transcript::history_role(role, &content))
                }
            } else {
                role
            };
            if role != "assistant" && !transcript::is_human(role) {
                return;
            }
            let mut attachments: Vec<jcode_session_types::StoredAttachment> = Vec::new();
            if let Some(items) = message["attachment_data"].get("items") {
                match serde::Deserialize::deserialize(items) {
                    Ok(parsed) => attachments = parsed,
                    Err(error) => eprintln!("Invalid stored preview attachments: {error}"),
                }
            }
            if content.trim().is_empty() && attachments.is_empty() {
                return;
            }
            if tail.len() == limit {
                tail.pop_front();
            }
            tail.push_back(HistoryMessage {
                // A flattened preview is not a canonical rendered history row,
                // so it must not borrow that row's stable id.
                id: None,
                attachments,
                response_stats: None,
                timestamp_ms: None,
                author: serde_json::from_value(message["author"].clone()).unwrap_or(None),
                role: role.to_owned(),
                content,
                tool: None,
                ask: None,
                memory: None,
            });
        };
        for message in value["messages"].as_array().into_iter().flatten() {
            append(message);
        }
        drop(value);
        if let Ok(journal) = std::fs::File::open(path.with_extension("journal.jsonl")) {
            use std::io::BufRead;
            for line in std::io::BufReader::new(journal)
                .lines()
                .map_while(Result::ok)
            {
                if let Ok(entry) = serde_json::from_str::<Value>(&line) {
                    for message in entry["append_messages"].as_array().into_iter().flatten() {
                        append(message);
                    }
                }
            }
        }
        tail.into_iter().collect()
    }

    pub(super) fn tool_done(&self, event: &Value, session_id: String) -> Vec<ServerFrame> {
        // The final frame retains the full output's structured metadata.
        let full_output = event["output"].as_str().unwrap_or("");
        let mut output = full_output;
        let call_id = event["id"].as_str().unwrap_or("");
        let mut frames = Vec::new();
        // 8 KiB remains below 48 KiB even with worst-case JSON escaping.
        const LIMIT: usize = 8192;
        while self.supports_tool_output_delta && output.len() > LIMIT {
            let (prefix, rest) = output.split_at(output.floor_char_boundary(LIMIT));
            frames.push(ServerFrame::event(ApiEvent::ToolOutputDelta {
                session_id: session_id.clone(),
                call_id: call_id.into(),
                delta: prefix.into(),
            }));
            output = rest;
        }
        frames.push(ServerFrame::event(ApiEvent::ToolDone {
            codemode: Self::codemode_summary(event),
            ask: Self::ask_record(event, event["name"].as_str().unwrap_or(""), full_output),
            session_id,
            call_id: call_id.into(),
            name: event["name"].as_str().unwrap_or("").to_string(),
            output: output.into(),
            error: event["error"].as_str().map(str::to_string),
            memory: Self::memory_display(event),
        }));
        frames
    }

    pub(super) fn tool_token_usage(event: &Value, session_id: String) -> Vec<ServerFrame> {
        match (
            event["call_id"].as_str(),
            <usize as serde::Deserialize>::deserialize(&event["argument_tokens"]),
            <usize as serde::Deserialize>::deserialize(&event["result_tokens"]),
        ) {
            (Some(call_id), Ok(argument_tokens), Ok(result_tokens)) => {
                vec![ServerFrame::event(ApiEvent::ToolTokenUsage {
                    session_id,
                    call_id: call_id.to_owned(),
                    argument_tokens,
                    result_tokens,
                })]
            }
            _ => vec![],
        }
    }

    pub(super) fn codemode_summary(
        event: &Value,
    ) -> Option<Box<jcode_harness_api::CodemodeSummary>> {
        event.get("codemode_status")?;
        serde::Deserialize::deserialize(event).ok()
    }

    /// Memory entries of a `memory` tool result, injection event or history
    /// row. Display-only: a malformed payload drops the entries, not the row.
    pub(super) fn memory_display(event: &Value) -> Option<Box<jcode_session_types::MemoryDisplay>> {
        match serde::Deserialize::deserialize(event.get("memory")?) {
            Ok(display) => Some(display),
            Err(error) => {
                eprintln!("Invalid memory display metadata: {error}");
                None
            }
        }
    }

    /// The typed answer of an `ask` row or event; sessions saved before records
    /// existed carry only the result text, which is rebuilt here.
    pub(super) fn ask_record(
        event: &Value,
        name: &str,
        content: &str,
    ) -> Option<Box<jcode_session_types::AskRecord>> {
        if let Some(typed) = event.get("ask").filter(|typed| !typed.is_null()) {
            return serde_json::from_value(typed.clone()).ok();
        }
        if !jcode_session_types::is_ask_tool(name) {
            return None;
        }
        jcode_session_types::AskRecord::from_legacy(content).map(Box::new)
    }

    pub(super) fn daemon_list<T: serde::de::DeserializeOwned>(
        event: &Value,
        field: &str,
    ) -> Result<Vec<T>, String> {
        // Older daemons may omit optional image lists. Present malformed data
        // is different: reporting an empty list would silently lose attachments.
        if event[field].is_null() {
            return Ok(Vec::new());
        }
        serde_json::from_value(event[field].clone())
            .map_err(|error| format!("invalid daemon {field}: {error}"))
    }

    pub(super) fn invalid_daemon_event(reply_to: Option<u64>, message: String) -> Vec<ServerFrame> {
        let event = ApiEvent::Error {
            code: ErrorCode::Internal,
            message,
        };
        vec![match reply_to {
            Some(id) => ServerFrame::reply(id, event),
            None => ServerFrame::event(event),
        }]
    }

    /// The decision record on a history row that records an ask an attached
    /// client opened. Tool rows carry their own record in `tool`.
    pub(super) fn history_client_ask(
        message: &Value,
    ) -> Option<Box<jcode_session_types::AskRecord>> {
        if message["role"] == "tool" {
            return None;
        }
        serde_json::from_value::<Box<jcode_session_types::AskRecord>>(message["ask"].clone())
            .ok()
            .filter(|record| record.opened_by.is_some())
    }

    /// Tool identity of a daemon `tool` history row, if it carries one.
    pub(super) fn history_tool(message: &Value) -> Option<jcode_harness_api::HistoryTool> {
        let data = &message["tool_data"];
        let id = data["id"].as_str().filter(|id| !id.is_empty())?;
        (message["role"] == "tool").then(|| jcode_harness_api::HistoryTool {
            codemode: Self::codemode_summary(message),
            ask_receipt: message["ask_receipt"].as_bool().unwrap_or(false),
            ask: Self::ask_record(
                message,
                data["name"].as_str().unwrap_or(""),
                message["content"].as_str().unwrap_or(""),
            ),
            duration_ms: message["tool_duration_ms"].as_u64(),
            is_error: message["is_error"].as_bool().unwrap_or(false),
            id: id.to_string(),
            name: data["name"].as_str().unwrap_or("").to_string(),
            input: data["input"].clone(),
        })
    }

    pub(super) fn attachment_recovery(event: &Value) -> Option<ServerFrame> {
        let directive = &event["reload_recovery"];
        let (continuation_message, reconnect_notice) = if let Some(message) =
            directive["continuation_message"].as_str()
        {
            (
                message.to_string(),
                directive["reconnect_notice"].as_str().map(str::to_string),
            )
        } else if event["activity"]["is_processing"].as_bool() != Some(true)
            && event["was_interrupted"].as_bool() == Some(true)
            && event["messages"]
                .as_array()
                .is_some_and(|messages| !messages.is_empty())
        {
            // Compatibility with daemons predating reload_recovery. Keep in
            // sync with ReloadContext::interrupted_session_continuation_message.
            ("Your session was interrupted by a server reload while a tool was running. The tool was aborted and results may be incomplete. Continue exactly where you left off and do not ask the user what to do next.".to_string(), None)
        } else {
            return None;
        };
        if continuation_message.trim().is_empty() {
            return None;
        }
        Some(ServerFrame::event(ApiEvent::SessionRecovery {
            session_id: event["session_id"].as_str()?.to_string(),
            continuation_message,
            reconnect_notice,
        }))
    }

    pub(super) fn applet_frame(session_id: &str, snapshot: &Value) -> Option<ServerFrame> {
        if session_id.is_empty() {
            return None;
        }
        // Missing means empty; malformed must not clear a valid snapshot.
        let snapshot = if snapshot.is_null() {
            jcode_harness_api::jcode_applet_types::AgentApplets::default()
        } else {
            serde_json::from_value(snapshot.clone()).ok()?
        };
        Some(ServerFrame::event(ApiEvent::AppletState {
            session_id: session_id.to_string(),
            snapshot,
        }))
    }

    pub(super) fn side_panel_frame(session_id: &str, snapshot: &Value) -> Option<ServerFrame> {
        if session_id.is_empty() {
            return None;
        }
        // Missing history state means empty: native history omits empty panels.
        // Malformed snapshots must not clear a previously valid document.
        let snapshot = if snapshot.is_null() {
            jcode_harness_api::SidePanelSnapshot::default()
        } else {
            serde_json::from_value(snapshot.clone()).ok()?
        };
        Some(ServerFrame::event(ApiEvent::SidePanelState {
            session_id: session_id.to_string(),
            snapshot,
        }))
    }
}
