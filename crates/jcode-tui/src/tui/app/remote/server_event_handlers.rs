use super::*;

pub(super) fn handle_runtime_command_response(
    app: &mut App,
    remote: &mut impl RemoteEventState,
    event: &ServerEvent,
) -> Option<bool> {
    if let ServerEvent::Done { id } = event
        && remote.finish_runtime_command(*id)
    {
        return Some(false);
    }

    // Control failures use the shared Error wire shape, but must not end an
    // unrelated active turn, trigger rate-limit retry, or discard draft input.
    if let ServerEvent::Error { id, message, .. } = event
        && remote.finish_runtime_command(*id)
    {
        app.push_display_message(DisplayMessage::error(message.clone()));
        return Some(true);
    }

    if let ServerEvent::RuntimeCommandResult {
        id,
        command,
        data,
        message,
    } = event
    {
        remote.finish_runtime_command(*id);
        if command == "mode"
            || (command == "skill_suggestion" && data.get("pinned_skills").is_some())
        {
            let names = serde_json::from_value::<Vec<String>>(data["pinned_skills"].clone())
                .unwrap_or_else(|_| {
                    data["pinned_skill"]
                        .as_str()
                        .map(str::to_owned)
                        .into_iter()
                        .collect()
                });
            app.session.set_pinned_skill_names(names);
            app.active_skill = app.session.pinned_skill().map(str::to_owned);
        }
        if command == "poke"
            && let Some(enabled) = data["poke_enabled"].as_bool()
        {
            app.auto_poke_incomplete_todos = enabled;
            app.auto_poke_default_on = enabled;
        }
        if !message.is_empty() {
            app.push_display_message(DisplayMessage::system(message.clone()));
        }
        return Some(true);
    }
    None
}

pub(super) fn handle_rollout_admission(
    app: &mut App,
    hold: Option<crate::protocol::RolloutAdmissionHold>,
) -> bool {
    if let Some(hold) = &hold {
        let help = if hold.cancellable {
            " Use /cancel-rollout to cancel."
        } else {
            ""
        };
        app.push_display_message(DisplayMessage::system(format!(
            "{}{}",
            hold.message(),
            help
        )));
    }
    app.rollout_hold = hold;
    true
}

pub(super) fn handle_ask_request(
    app: &mut App,
    request_id: String,
    tool_call_id: String,
    kind: jcode_session_types::AskKind,
    questions: Vec<crate::protocol::AskQuestion>,
    revision: Option<u64>,
    body: Option<Box<jcode_applet_types::View>>,
) -> bool {
    if !tool_call_id.is_empty() {
        let input = serde_json::json!({"questions": questions});
        if let Some(tool) = app
            .streaming_tool_calls
            .iter_mut()
            .find(|tool| tool.id == tool_call_id)
        {
            if tool.input.get("questions").is_none() {
                tool.input = input;
            }
        } else {
            app.streaming_tool_calls.push(ToolCall {
                id: tool_call_id.clone(),
                name: jcode_session_types::ASK_TOOL_NAME.into(),
                input,
                intent: None,
                thought_signature: None,
            });
        }
    }
    app.open_ask_picker(request_id, tool_call_id, kind, questions, revision, body);
    true
}

/// Typed data a finished tool result carries next to its text.
pub(super) struct ToolReceipts {
    pub(super) codemode: Option<Box<jcode_session_types::CodemodeSummary>>,
    pub(super) ask: Option<Box<jcode_session_types::AskRecord>>,
}

pub(super) fn handle_todos(
    app: &mut App,
    remote: &impl RemoteEventState,
    session_id: String,
    payload: String,
    pushes: bool,
) -> bool {
    // A resume pushes the current snapshot before History. Even a byte-identical
    // answer on reconnect satisfies the first poll, but a stale session cannot.
    let expected = app
        .active_client_session_id()
        .or(app.resume_session_id.as_deref());
    if expected != Some(session_id.as_str()) {
        return false;
    }
    app.remote_todos_pushed = pushes;
    if pushes && !remote.has_loaded_history() {
        app.remote_todos_requested_at = Some(Instant::now());
    }
    app.receive_remote_todos(session_id, payload)
}

fn tool_duration_secs(
    name: &str,
    output: &str,
    error: Option<&str>,
    observed: Option<f32>,
) -> Option<f32> {
    DisplayMessage::tool_duration_from_output(output)
        .or_else(|| error.and_then(DisplayMessage::tool_duration_from_output))
        .or_else(|| {
            // A provider may send only the completed search. In that case a
            // sub-millisecond interval measures event dispatch, not the search.
            observed.filter(|&seconds| {
                name != crate::message::provider_native::PROVIDER_NATIVE_WEB_SEARCH_TOOL
                    || seconds >= 0.001
            })
        })
}

pub(super) fn handle_tool_done(
    app: &mut App,
    remote: &mut impl RemoteEventState,
    id: String,
    name: String,
    output: String,
    error: Option<String>,
    receipts: ToolReceipts,
) -> bool {
    use jcode_tui_tool_display::tool_receipt;

    // The output can include completed batch siblings that the shorter error
    // omits. Use the error only if there's no body after the timing header.
    let failed = error.is_some();
    let fallback = error
        .as_deref()
        .filter(|_| tool_receipt(&name, &output).is_empty());
    let completion =
        remote
            .tool_events()
            .complete_tool(&id, &name, fallback.unwrap_or(&output), !failed);
    let duration_secs = tool_duration_secs(
        &name,
        &output,
        error.as_deref(),
        completion.observed_duration,
    );
    let output = match (fallback.is_some(), error) {
        (true, Some(reason)) => reason,
        _ => output,
    };
    let display_output = if failed {
        let receipt = tool_receipt(&name, &output);
        if receipt.is_empty() {
            "Error: No diagnostic captured".to_string()
        } else if let Some(reason) = receipt.strip_prefix("error:") {
            // A lowercase diagnostic alone can be quoted data from a read.
            format!("Error:{reason}")
        } else if ["Error:", "Failed:", "[Error]"]
            .iter()
            .any(|prefix| receipt.starts_with(prefix))
        {
            output.clone()
        } else {
            format!("Error: {output}")
        }
    } else {
        completion.display_output
    };
    let existing_tool_call = app
        .streaming_tool_calls
        .iter()
        .find(|tc| tc.id == id)
        .cloned();
    let tool_call = existing_tool_call.unwrap_or_else(|| ToolCall {
        id: id.clone(),
        name: name.clone(),
        input: serde_json::Value::Null,
        intent: None,
        thought_signature: None,
    });
    app.commit_pending_streaming_assistant_message();
    crate::tui::mermaid::clear_streaming_preview_diagram();
    let is_batch = tool_call.name == "batch";
    app.observe_tool_result(&tool_call, &output, failed, None);
    app.note_tool_completed(&tool_call, failed);
    app.note_tool_completed_for_subscribe_nudge(&tool_call, duration_secs, &output, failed);
    // A daemon from before ask records sends only the result text.
    let ask = receipts.ask.or_else(|| {
        jcode_session_types::is_ask_tool(&name)
            .then(|| jcode_session_types::AskRecord::from_legacy(&output))
            .flatten()
            .map(Box::new)
    });
    app.push_display_message(DisplayMessage {
        role: "tool".to_string(),
        content: display_output,
        tool_calls: vec![],
        duration_secs,
        title: None,
        tool_data: Some(tool_call.clone()),
        codemode: receipts.codemode,
        ask,
    });
    app.note_todo_gate_result(&tool_call, &output, failed);
    if is_batch {
        app.batch_progress = None;
    }
    // Only remove the completed call. When the model emits several tool calls
    // in one assistant message, siblings that already streamed their parsed
    // input/intent are still waiting for their own ToolDone; clearing the
    // whole list here made their rows render with no intent or summary.
    app.streaming_tool_calls.retain(|tc| tc.id != id);
    app.stream_message_ended = false;
    app.status = ProcessingStatus::Streaming;
    true
}

pub(super) fn handle_generated_image(
    app: &mut App,
    id: String,
    path: String,
    metadata_path: Option<String>,
    output_format: String,
    revised_prompt: Option<String>,
) -> bool {
    app.set_stream_output_counting(false);
    app.commit_pending_streaming_assistant_message();
    let input = crate::message::generated_image_tool_input(
        &path,
        metadata_path.as_deref(),
        &output_format,
        revised_prompt.as_deref(),
    );
    let tool_call = ToolCall {
        id: id.clone(),
        name: crate::message::GENERATED_IMAGE_TOOL_NAME.to_string(),
        input,
        intent: Some("OpenAI native image generation".to_string()),
        thought_signature: None,
    };
    let summary = crate::message::generated_image_summary(
        &path,
        metadata_path.as_deref(),
        &output_format,
        revised_prompt.as_deref(),
    );
    app.push_display_message(DisplayMessage {
        role: "tool".to_string(),
        content: summary,
        tool_calls: vec![],
        duration_secs: None,
        title: Some("Generated image".to_string()),
        tool_data: Some(tool_call),
        codemode: None,
        ask: None,
    });
    app.status = ProcessingStatus::Streaming;
    true
}

pub(super) fn handle_compact_result(app: &mut App, message: String, success: bool) -> bool {
    if !success {
        app.display_messages
            .retain(|row| !row.compaction_is_running());
    }
    app.push_display_message(DisplayMessage::system(message));
    if success {
        app.set_status_notice("Context compaction queued");
    } else {
        app.set_status_notice("Compaction failed");
    }
    false
}

pub(super) fn handle_resume_all_result(app: &mut App, resumed: usize, message: String) -> bool {
    app.push_display_message(DisplayMessage::system(message));
    if resumed == 0 {
        app.set_status_notice("No sessions to resume");
    } else if resumed == 1 {
        app.set_status_notice("Resuming 1 session");
    } else {
        app.set_status_notice(format!("Resuming {} sessions", resumed));
    }
    false
}

#[test]
fn native_search_duration_ignores_only_unmeasurable_client_timing() {
    let dispatch = Some(0.000016);
    assert_eq!(
        tool_duration_secs("web_search", "done", None, dispatch),
        None
    );
    assert_eq!(
        tool_duration_secs("websearch", "done", None, dispatch),
        dispatch
    );
    assert_eq!(
        tool_duration_secs("web_search", "done", None, Some(0.001)),
        Some(0.001)
    );
    assert_eq!(
        tool_duration_secs(
            "web_search",
            "[tool timing: duration=0ms] done",
            None,
            dispatch
        ),
        Some(0.0)
    );
}
