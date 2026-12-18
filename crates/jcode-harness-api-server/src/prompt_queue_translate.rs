use super::*;

impl BridgeState {
    pub(super) fn translate_interrupt_result_event(
        &mut self,
        kind: &str,
        event: &Value,
    ) -> Vec<ServerFrame> {
        match kind {
            "soft_interrupts_cancelled" => {
                let id = event["id"].as_u64().unwrap_or(0);
                let Some(api_id) = self.take_simple(id, SimpleKind::SoftInterruptCancel) else {
                    return vec![];
                };
                let strings = |key: &str| -> Vec<String> {
                    event[key]
                        .as_array()
                        .map(|ids| {
                            ids.iter()
                                .filter_map(|id| id.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default()
                };
                vec![ServerFrame::reply(
                    api_id,
                    ApiEvent::SoftInterruptsCancelled {
                        cancelled: strings("cancelled"),
                        not_queued: strings("not_queued"),
                    },
                )]
            }
            "background_tool_result" => {
                let id = event["id"].as_u64().unwrap_or(0);
                let Some(api_id) = self.take_simple(id, SimpleKind::BackgroundTool) else {
                    return vec![];
                };
                vec![ServerFrame::reply(
                    api_id,
                    ApiEvent::BackgroundToolResult {
                        moved: event["moved"].as_bool().unwrap_or(false),
                        tool_call_id: event["tool_call_id"].as_str().map(str::to_string),
                        tool_name: event["tool_name"].as_str().map(str::to_string),
                    },
                )]
            }
            _ => vec![],
        }
    }

    pub(super) fn translate_prompt_queue_event(
        &mut self,
        kind: &str,
        event: &Value,
        session: impl Fn(&Self) -> String,
    ) -> Vec<ServerFrame> {
        match kind {
            "queued_prompt_rejected" => {
                let id = event["id"].as_u64().unwrap_or(0);
                let Some(api_id) = self.take_simple(id, SimpleKind::QueueControl) else {
                    return vec![];
                };
                let skill = event["skill"].as_str().unwrap_or("");
                let code = if event["reason"] == "unknown_skill" {
                    ErrorCode::UnknownSkill
                } else {
                    ErrorCode::InvalidRequest
                };
                vec![ServerFrame::reply(
                    api_id,
                    ApiEvent::Error {
                        code,
                        message: format!("Skill '{skill}' is not installed on the server"),
                    },
                )]
            }
            "rollout_admission" => {
                let Some(session_id) = self.session_id.clone() else {
                    return vec![];
                };
                let Ok(hold) = serde_json::from_value(event["hold"].clone()) else {
                    return vec![];
                };
                vec![ServerFrame::event(ApiEvent::RolloutAdmission {
                    session_id,
                    hold,
                })]
            }
            "queued_prompts" => {
                let id = event["id"].as_u64().unwrap_or(0);
                let prompts = match serde_json::from_value(event["prompts"].clone()) {
                    Ok(prompts) => prompts,
                    Err(_) => return vec![],
                };
                let payload = ApiEvent::QueuedPrompts {
                    session_id: session(self),
                    prompts,
                };
                match self.take_simple(id, SimpleKind::QueueSnapshot) {
                    Some(api_id) => vec![ServerFrame::reply(api_id, payload)],
                    None => vec![ServerFrame::event(payload)],
                }
            }
            "queued_prompt_removed" => {
                let id = event["id"].as_u64().unwrap_or(0);
                let Some(api_id) = self.take_simple(id, SimpleKind::QueueRemoval) else {
                    return vec![];
                };
                let Ok(outcome) = serde_json::from_value(event["outcome"].clone()) else {
                    return vec![ServerFrame::reply(
                        api_id,
                        ApiEvent::Error {
                            code: ErrorCode::Internal,
                            message: "invalid queued prompt removal outcome".into(),
                        },
                    )];
                };
                vec![ServerFrame::reply(
                    api_id,
                    ApiEvent::QueuedPromptRemoved {
                        session_id: session(self),
                        prompt_id: event["prompt_id"].as_str().unwrap_or("").to_string(),
                        outcome,
                    },
                )]
            }
            "queued_prompt_edited" => {
                let id = event["id"].as_u64().unwrap_or(0);
                let Some(api_id) = self.take_simple(id, SimpleKind::QueueEdit) else {
                    return vec![];
                };
                let Ok(outcome) = serde_json::from_value(event["outcome"].clone()) else {
                    return vec![ServerFrame::reply(
                        api_id,
                        ApiEvent::Error {
                            code: ErrorCode::Internal,
                            message: "invalid queued prompt edit outcome".into(),
                        },
                    )];
                };
                vec![ServerFrame::reply(
                    api_id,
                    ApiEvent::QueuedPromptEdited {
                        session_id: session(self),
                        prompt_id: event["prompt_id"].as_str().unwrap_or("").to_string(),
                        outcome,
                    },
                )]
            }
            _ => vec![],
        }
    }

    pub(super) fn translate_prompt_queue_request(
        &mut self,
        req: &str,
        api_id: u64,
        request: &Value,
    ) -> Vec<Outbound> {
        match req {
            "cancel_rollout" => {
                let id = self.legacy_id();
                self.pending_simple.push((id, api_id, SimpleKind::OkOnDone));
                vec![Outbound::Legacy(json!({
                    "type": "cancel_rollout", "id": id, "rollout_id": request["rollout_id"],
                }))]
            }
            "queue_prompt"
            | "set_queued_prompt_mode"
            | "interrupt_queued_prompt"
            | "interrupt_queued_prompts"
            | "get_queued_prompts"
            | "remove_queued_prompt"
            | "reorder_queued_prompts"
            | "set_queued_prompt_editing"
            | "edit_queued_prompt" => {
                if !self.queued_prompts_supported {
                    return vec![Outbound::Reply(ServerFrame::reply(
                        api_id,
                        ApiEvent::Error {
                            code: ErrorCode::Internal,
                            message: "daemon does not advertise queued_prompts".into(),
                        },
                    ))];
                }
                if matches!(req, "queue_prompt" | "set_queued_prompt_mode")
                    && request["mode"] == "queue"
                    && !self.queued_prompt_fifo_supported
                {
                    return Self::error_reply(
                        api_id,
                        ErrorCode::InvalidRequest,
                        "daemon does not advertise queued_prompt_fifo_v1",
                    );
                }
                if req == "queue_prompt"
                    && request["active_skill"].is_string()
                    && !self.queued_prompt_active_skill_supported
                {
                    return Self::error_reply(
                        api_id,
                        ErrorCode::InvalidRequest,
                        "daemon does not advertise queued_prompt_active_skill",
                    );
                }
                if req == "queue_prompt"
                    && request["run_skill"].is_string()
                    && !self.queued_skill_invocation_supported
                {
                    return Self::error_reply(
                        api_id,
                        ErrorCode::InvalidRequest,
                        "daemon does not advertise queued_skill_invocation_v1",
                    );
                }
                if matches!(req, "queue_prompt" | "edit_queued_prompt")
                    && request["attachments"]
                        .as_array()
                        .is_some_and(|items| !items.is_empty())
                    && !self.file_attachments_supported
                {
                    return Self::error_reply(
                        api_id,
                        ErrorCode::InvalidRequest,
                        "daemon does not advertise file_attachments_v1",
                    );
                }
                if req == "interrupt_queued_prompts"
                    && !self.queued_prompt_batch_interrupt_supported
                {
                    return vec![Outbound::Reply(ServerFrame::reply(
                        api_id,
                        ApiEvent::Error {
                            code: ErrorCode::Internal,
                            message: "daemon does not advertise queued_prompt_batch_interrupt_v1"
                                .into(),
                        },
                    ))];
                }
                if matches!(req, "remove_queued_prompt" | "reorder_queued_prompts")
                    && !self.queued_prompt_mutations_supported
                {
                    return vec![Outbound::Reply(ServerFrame::reply(
                        api_id,
                        ApiEvent::Error {
                            code: ErrorCode::Internal,
                            message: "daemon does not advertise queued_prompt_mutations_v1".into(),
                        },
                    ))];
                }
                if matches!(req, "set_queued_prompt_editing" | "edit_queued_prompt")
                    && !self.queued_prompt_editing_supported
                {
                    return vec![Outbound::Reply(ServerFrame::reply(
                        api_id,
                        ApiEvent::Error {
                            code: ErrorCode::Internal,
                            message: "daemon does not advertise queued_prompt_editing".into(),
                        },
                    ))];
                }
                let id = self.legacy_id();
                let kind = if req == "get_queued_prompts" {
                    SimpleKind::QueueSnapshot
                } else if req == "remove_queued_prompt" {
                    SimpleKind::QueueRemoval
                } else if req == "edit_queued_prompt" {
                    SimpleKind::QueueEdit
                } else {
                    SimpleKind::QueueControl
                };
                self.pending_simple.push((id, api_id, kind));
                let mut forwarded = request.clone();
                forwarded["type"] = json!(req);
                forwarded["id"] = json!(id);
                if let Some(object) = forwarded.as_object_mut() {
                    object.remove("req");
                    object.remove("session_id");
                }
                vec![Outbound::Legacy(forwarded)]
            }
            _ => vec![],
        }
    }
}
