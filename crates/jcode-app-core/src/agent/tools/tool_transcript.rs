//! Repair tool calls that never recorded a result.
use super::{Agent, ContentBlock, Role, StoredMessage, id, logging, runtime_recovery};

impl Agent {
    pub(crate) fn seal_ended_turn_tools(&mut self) {
        if !self.is_graceful_shutdown() {
            self.reset_tool_output_tracking();
            let session_id = self.session.id().to_string();
            self.repair_missing_tool_outputs_with(
                &|id| runtime_recovery::ended_turn_tool_text(&session_id, id),
                false,
            );
        }
    }

    /// Called only after the stopped turn future has been dropped. Its
    /// foreground tool has been aborted and cannot publish a result anymore.
    pub(crate) fn repair_force_stopped_tools(
        &mut self,
        start_index: usize,
    ) -> Vec<(String, String)> {
        let results: std::collections::HashSet<String> = self
            .session
            .iter_messages()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                _ => None,
            })
            .collect();
        let pending = self
            .session
            .iter_messages()
            .skip(start_index)
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolUse { id, name, .. } if !results.contains(id) => {
                    Some((id.clone(), name.clone()))
                }
                _ => None,
            })
            .collect();
        self.reset_tool_output_tracking();
        self.tool_output_scan_index = start_index.min(self.session.message_count());
        if self.repair_missing_tool_outputs_with(&|_| "[Tool stopped by user]".to_string(), false)
            == 0
        {
            self.persist_session_best_effort("force-stopped turn");
        }
        pending
    }

    pub(super) fn repair_missing_tool_outputs_with(
        &mut self,
        text_for: &dyn Fn(&str) -> String,
        skip_inflight: bool,
    ) -> usize {
        if self.tool_output_scan_index > self.session.message_count() {
            self.reset_tool_output_tracking();
        }

        let scan_start = self.tool_output_scan_index;
        let mut new_result_ids = Vec::new();
        let mut assistant_tool_uses: Vec<(usize, Vec<String>)> = Vec::new();

        for (index, msg) in self.session.iter_messages().enumerate().skip(scan_start) {
            match msg.role {
                Role::User => {
                    for block in &msg.content {
                        if let ContentBlock::ToolResult { tool_use_id, .. } = block {
                            new_result_ids.push(tool_use_id.clone());
                        }
                    }
                }
                Role::Assistant => {
                    let tool_uses = msg
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    if !tool_uses.is_empty() {
                        assistant_tool_uses.push((index, tool_uses));
                    }
                }
            }
        }

        self.tool_result_ids.extend(new_result_ids);

        let mut missing_repairs: Vec<(usize, Vec<String>)> = Vec::new();
        for (index, tool_uses) in assistant_tool_uses {
            let mut missing_for_message = Vec::new();
            for id in tool_uses {
                self.tool_call_ids.insert(id.clone());
                if self.tool_result_ids.contains(&id) {
                    continue;
                }
                // A tool that is still executing is not an interrupted tool:
                // its real result is on the way, and synthesizing a
                // placeholder now produces a duplicate tool_result that
                // Anthropic rejects outright. See `tool::inflight`.
                if skip_inflight && crate::tool::inflight::is_tool_in_flight(self.session.id(), &id)
                {
                    logging::info(&format!(
                        "Skipping missing tool-output repair for {id}: tool is still executing"
                    ));
                    continue;
                }
                missing_for_message.push(id);
            }
            if !missing_for_message.is_empty() {
                missing_repairs.push((index, missing_for_message));
            }
        }

        self.tool_output_scan_index = self.session.message_count();

        let mut repaired = 0usize;
        let mut inserted = 0usize;
        for (index, missing_for_message) in missing_repairs {
            for (offset, id) in missing_for_message.iter().enumerate() {
                let tool_block = ContentBlock::ToolResult {
                    tool_use_id: id.clone(),
                    content: text_for(id),
                    is_error: Some(true),
                };
                let stored_message = StoredMessage {
                    memory: None,
                    codemode: None,
                    ask: None,
                    attachment_data: None,
                    id: id::new_id("message"),
                    role: Role::User,
                    content: vec![tool_block].into(),
                    display_role: None,
                    author: None,
                    timestamp: Some(chrono::Utc::now()),
                    tool_started_at_ms: None,
                    tool_duration_ms: None,
                    attempts_without_usage: None,
                    token_usage: None,
                };
                self.record_inserted_transcript_message(&stored_message);
                self.session
                    .insert_message(index + 1 + inserted + offset, stored_message);
                self.tool_result_ids.insert(id.clone());
                repaired += 1;
            }
            inserted += missing_for_message.len();
        }

        self.tool_output_scan_index = self.session.message_count();
        if repaired > 0 {
            self.persist_session_best_effort("missing tool-output repair");
            self.cache_tracker.reset();
            self.kv_cache_monitor.reset();
            self.tool_lock.unlock();
            self.tool_lock.rearm_late_register();
        }

        repaired
    }

    pub(super) fn reset_tool_output_tracking(&mut self) {
        self.tool_call_ids.clear();
        self.tool_result_ids.clear();
        self.tool_output_scan_index = 0;
    }
}
