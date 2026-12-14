use super::{App, DisplayMessage};

impl App {
    pub(super) fn handle_injected_context(
        &mut self,
        content: String,
        display_role: Option<String>,
        point: String,
        tools_skipped: Option<usize>,
    ) -> bool {
        crate::logging::info(&format!(
            "REMOTE_INTERRUPT_EVENT_RECEIVED kind=soft_interrupt_injected session={:?} point={} display_role={:?} tools_skipped={:?} content_bytes={} content_chars={} pending_soft_interrupts={}",
            self.remote_session_id,
            point,
            display_role,
            tools_skipped,
            content.len(),
            content.chars().count(),
            self.pending_soft_interrupts.len()
        ));
        let ops = self.stream_buffer.flush();
        self.apply_stream_ops(ops);
        if !self.streaming.streaming_text.is_empty() {
            let duration = self.display_turn_duration_secs();
            let flushed = self.take_streaming_text();
            let flushed = self.collapse_reasoning_for_commit(flushed);
            if !flushed.trim().is_empty() {
                self.push_display_message(DisplayMessage {
                    role: "assistant".to_string(),
                    content: flushed,
                    tool_calls: vec![],
                    duration_secs: duration,
                    title: None,
                    tool_data: None,
                    codemode: None,
                    ask: None,
                });
            }
            self.push_turn_footer(duration);
        }
        let injected_images = self.mark_soft_interrupt_injected(&content);
        let legacy_todo = (display_role.is_none() && crate::todo::is_auto_poke_message(&content))
            || (matches!(display_role.as_deref(), None | Some("system"))
                && crate::todo::auto_poke_display_summary(&content).is_some());
        let role = display_role.unwrap_or_else(|| "user".to_string());
        let wake = jcode_session_types::WakeKinds::from_display_role(&role);
        if role == "background_task"
            || wake.is_some_and(|kinds| {
                kinds
                    .iter()
                    .any(|kind| kind == jcode_session_types::WakeKind::BackgroundFinished)
            })
        {
            if let Some(completed) =
                crate::message::parse_background_task_notification_markdown(&content)
            {
                let status = if completed.status.contains("completed") {
                    crate::tui::BackgroundTaskRowStatus::Completed
                } else {
                    crate::tui::BackgroundTaskRowStatus::Failed
                };
                let label = crate::message::background_task_display_label(
                    &completed.tool_name,
                    completed.display_name.as_deref(),
                );
                self.finish_background_task(completed.task_id, label, status);
            }
            // Task chrome does not replace a chronological delivery entry.
            self.push_display_message(DisplayMessage::background_task(content.clone()));
        } else if let Some(kinds) = wake {
            self.push_display_message(wake_display_message(kinds, content.clone()));
        } else if legacy_todo {
            let label = jcode_session_types::WakeKind::TodoReminder.label();
            let text = crate::todo::auto_poke_display_summary(&content)
                .or_else(|| content.trim().lines().next())
                .map_or_else(
                    || label.to_owned(),
                    |summary| format!("{label} · {summary}"),
                );
            self.push_display_message(DisplayMessage::system(text));
        } else if role == "file_activity"
            || (role == "system" && content.starts_with("⚠ File activity: "))
        {
            // The stacked file-activity row already shows these edits.
            // Add a row only when this client never received them.
            if self.file_activity_stack.is_none() {
                let row =
                    super::super::super::remote_notifications::typed_file_activity_display_message(
                        &content,
                    )
                    .unwrap_or_else(|| DisplayMessage::system(content.clone()));
                self.push_display_message(row);
            }
        } else if let Some(swarm) =
            super::super::super::remote_notifications::swarm_delivery_display_message(&content)
        {
            if !self.swarm_notifications.consume_dm_receipt(&content) {
                self.push_display_message(swarm);
            }
        } else if let Some(reminder) =
            super::super::super::turn::system_reminder::system_reminder_body(&content)
        {
            // A reminder that follows a swarm delivery only tells the model
            // how to reply to the row above it. Other reminders get their
            // own row, without the model-facing tags.
            let annotates_swarm_row = self
                .display_messages()
                .last()
                .is_some_and(|message| message.role == "swarm");
            if !annotates_swarm_row && !reminder.is_empty() {
                // The late MCP announcement lists every tool with its
                // schema for the model. Show only a one-line summary.
                let shown =
                    super::super::super::turn::system_reminder::late_mcp_announcement_summary(
                        reminder,
                    )
                    .unwrap_or_else(|| reminder.to_string());
                self.push_display_message(
                    DisplayMessage::system(shown).with_title("Context notification"),
                );
            }
        } else if role == jcode_tui_messages::jarvis::JARVIS_USER_ROLE {
            self.push_display_message(DisplayMessage::jarvis_user(content.clone()));
            if !injected_images.is_empty() {
                self.publish_user_image_previews(&injected_images);
            }
        } else {
            // Do not coalesce repeated system injections: each delivery is
            // its own event in the conversation timeline.
            let is_user = role == "user";
            let title = (role == "system").then(|| "Context notification".to_string());
            self.push_display_message(DisplayMessage {
                role,
                content: content.clone(),
                tool_calls: vec![],
                duration_secs: None,
                title,
                tool_data: None,
                codemode: None,
                ask: None,
            });
            if is_user && !injected_images.is_empty() {
                self.publish_user_image_previews(&injected_images);
            }
        }
        if let Some(n) = tools_skipped {
            self.set_status_notice(format!("⚡ {} tool(s) skipped", n));
        }
        false
    }
}

pub(super) fn wake_display_message(
    kinds: jcode_session_types::WakeKinds,
    content: String,
) -> DisplayMessage {
    use jcode_session_types::WakeKind;
    if kinds
        .iter()
        .any(|kind| kind == WakeKind::BackgroundFinished)
    {
        DisplayMessage::background_task(content)
    } else if kinds.iter().all(WakeKind::is_batched) {
        DisplayMessage::system(
            content
                .lines()
                .next()
                .map_or_else(String::new, str::to_owned),
        )
    } else {
        DisplayMessage::system(format!("{}\n\n{content}", kinds.label()))
    }
}
