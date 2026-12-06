//! Approval notes gathered while a scoped swarm call runs, appended to whatever
//! the caller sees (a message, a queued-cold reply, or a spawn result).

use crate::protocol::ServerEvent;
use crate::tool::ToolOutput;
use anyhow::Result;
use serde_json::json;

/// A spawned session and the approval notes its spawn collected.
pub(super) type Spawned = (String, Vec<String>);

/// Append `notes` to a message shown to the caller.
pub(super) fn append_notes(text: &mut String, notes: &[String]) {
    for note in notes {
        crate::tool::interactive::append_approval_note(text, Some(note));
    }
}

/// Append the approval notes a `swarm_message` reply carries to its output.
pub(super) fn wake(mut output: ToolOutput, response: &ServerEvent) -> ToolOutput {
    if let ServerEvent::RuntimeCommandResult { command, data, .. } = response
        && command == "swarm_message"
        && let Some(notes) = data["approval_notes"].as_array()
    {
        for note in notes {
            crate::tool::interactive::append_approval_note(&mut output.output, note.as_str());
        }
    }
    output
}

/// A queued-cold `swarm_message` reply, which carries no immediate recipient.
pub(super) fn queued_cold_output(response: &ServerEvent) -> Option<ToolOutput> {
    match response {
        ServerEvent::RuntimeCommandResult {
            command,
            data,
            message,
            ..
        } if command == "swarm_message" && data["status"] == "queued_cold" => {
            Some(wake(ToolOutput::new(message.clone()), response))
        }
        _ => None,
    }
}

/// The output of an external DM send.
pub(super) fn external_dm_output(response: &ServerEvent, body: &str) -> Option<ToolOutput> {
    let ServerEvent::RuntimeCommandResult { command, data, .. } = response else {
        return None;
    };
    if command != "swarm_message" {
        return None;
    }
    let target = data["external_target"].as_str()?;
    let text = match data["status"].as_str()? {
        "queued_cold" => format!("External DM queued for {target}: {body}"),
        "sent" => format!("External DM sent to {target}: {body}"),
        _ => return None,
    };
    Some(wake(
        ToolOutput::new(text).with_metadata(json!({"external_dm_target": target})),
        response,
    ))
}

/// Append the approval notes a spawn collected to its assignment result.
pub(super) fn spawn_result(result: Result<ToolOutput>, notes: &[String]) -> Result<ToolOutput> {
    if notes.is_empty() {
        return result;
    }
    match result {
        Ok(mut output) => {
            append_notes(&mut output.output, notes);
            Ok(output)
        }
        Err(error) => {
            let mut message = format!("{error:#}");
            append_notes(&mut message, notes);
            Err(anyhow::anyhow!(message))
        }
    }
}
