use super::*;

pub(super) fn done(event: &Value, session_id: String) -> Vec<ServerFrame> {
    vec![ServerFrame::event(ApiEvent::ToolDone {
        codemode: BridgeState::codemode_summary(event),
        ask: BridgeState::ask_record(
            event,
            event["name"].as_str().unwrap_or(""),
            event["output"].as_str().unwrap_or(""),
        ),
        session_id,
        call_id: event["id"].as_str().unwrap_or("").to_string(),
        name: event["name"].as_str().unwrap_or("").to_string(),
        output: event["output"].as_str().unwrap_or("").to_string(),
        error: event["error"].as_str().map(str::to_string),
    })]
}

pub(super) fn usage(event: &Value, session_id: String) -> Vec<ServerFrame> {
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
