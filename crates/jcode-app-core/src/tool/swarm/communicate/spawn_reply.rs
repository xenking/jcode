//! Format the `swarm spawn` reply from a coordinator's spawn response.

use crate::tool::ToolOutput;
use jcode_message_types::WorkerSpeedStatus;
use jcode_session_types::WorkerIsolation;

pub(super) struct SpawnedReply<'a> {
    pub new_session_id: String,
    pub isolation: WorkerIsolation,
    pub working_dir: Option<String>,
    pub worker_speed: Option<WorkerSpeedStatus>,
    pub tools: Option<Vec<String>>,
    pub approval_notes: Vec<String>,
    pub lane: Option<(&'a str, usize)>,
}

pub(super) fn output(reply: SpawnedReply<'_>) -> ToolOutput {
    let SpawnedReply {
        new_session_id,
        isolation,
        working_dir,
        worker_speed,
        tools,
        approval_notes,
        lane,
    } = reply;
    let speed = worker_speed
        .as_ref()
        .map_or_else(String::new, |speed| format!("\n{speed}"));
    let checkout = crate::comm_format::format_worker_checkout(isolation, working_dir.as_deref());
    let tool_line = match tools.as_ref() {
        Some(tools) => {
            if tools.is_empty() {
                "\nTools: none".to_owned()
            } else {
                format!("\nTools: {}", tools.join(", "))
            }
        }
        None => String::new(),
    };
    let mut message = format!("Spawned new agent: {new_session_id}{speed}\n{checkout}{tool_line}");
    if let Some((lane_id, seeded)) = lane {
        message.push_str(&format!(
            "\nLane {lane_id}: seeded {seeded} synced todo item(s) before startup."
        ));
    }
    super::reasoning::append_notes(&mut message, &approval_notes);
    let mut metadata = if let Some((lane_id, seeded)) = lane {
        serde_json::json!({"session_id": new_session_id, "lane": lane_id, "seeded_todo_count": seeded, "lane_synced": true, "worker_speed": worker_speed, "isolation": isolation, "working_dir": working_dir})
    } else {
        serde_json::json!({"session_id": new_session_id, "worker_speed": worker_speed, "isolation": isolation, "working_dir": working_dir})
    };
    if let Some(tools) = &tools {
        metadata["tools"] = serde_json::json!(tools);
    }
    ToolOutput::new(message).with_metadata(metadata)
}
