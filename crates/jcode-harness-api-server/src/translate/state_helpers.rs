use super::*;

impl BridgeState {
    pub(super) fn jcode_home() -> Option<std::path::PathBuf> {
        jcode_env::var_os("JCODE_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                jcode_env::var_os("HOME").map(|home| std::path::Path::new(&home).join(".jcode"))
            })
    }

    pub(super) fn confirm_session(&mut self, id: String) {
        #[cfg(unix)]
        if let Some(workspace) = self.owner_workspace.as_mut() {
            workspace.reset();
        }
        self.session_id = Some(id);
    }

    /// Seed a connection from what the daemon advertised and what the client
    /// said in its Hello.
    pub fn open(daemon: &DaemonCapabilities, hello: &Value, client_name: &str) -> Self {
        Self {
            session_tools_supported: daemon.session_tools(),
            session_tool_policy_supported: daemon.session_tool_policy(),
            session_followup_policy_supported: daemon.session_followup_policy(),
            agent_started_session_supported: daemon.agent_started_session(),
            side_questions_supported: daemon.side_questions(),
            routing_supported: daemon.routing(),
            client_asks_supported: daemon.client_asks(),
            desktop_state_supported: daemon.desktop_state(),
            desktop_activity_supported: daemon.desktop_activity(),
            force_stop_turn_supported: daemon.force_stop_turn(),
            session_close_supported: daemon.session_close(),
            agent_messages_supported: daemon.agent_messages(),
            agent_messages_recipient_swarm_supported: daemon.agent_messages_recipient_swarm(),
            supports_user_response: hello["supports_user_response"].as_bool().unwrap_or(false),
            supports_applets: hello["supports_applets"].as_bool(),
            supports_tool_output_delta: hello["supports_tool_output_delta"]
                .as_bool()
                .unwrap_or(false),
            client_name: Some(client_name.to_string()).filter(|n| !n.is_empty()),
            runtime_commands_supported: daemon.runtime_commands(),
            persistent_budget_supported: daemon.persistent_budget(),
            soft_interrupt_ids_supported: daemon.soft_interrupt_ids(),
            queued_prompts_supported: daemon.queued_prompts(),
            queued_prompt_fifo_supported: daemon.queued_prompt_fifo(),
            file_attachments_supported: daemon.file_attachments(),
            reply_attachments_supported: daemon.reply_attachments(),
            history_attachments_supported: daemon.history_attachments(),
            queued_prompt_batch_interrupt_supported: daemon.queued_prompt_batch_interrupt(),
            queued_prompt_mutations_supported: daemon.queued_prompt_mutations(),
            queued_prompt_editing_supported: daemon.queued_prompt_editing(),
            queued_prompt_active_skill_supported: daemon.queued_prompt_active_skill(),
            queued_skill_invocation_supported: daemon.queued_skill_invocation(),
            bounded_history_supported: daemon.bounded_history(),
            ..Self::with_crash_on_disconnect(client_name.starts_with("jcode-desktop-"))
        }
    }

    pub(crate) fn with_transport(
        mut self,
        mode: crate::BridgeMode,
        client_name: Option<String>,
        stored_result_supported: bool,
    ) -> Self {
        #[cfg(unix)]
        {
            self.owner_workspace = session_workspace::OwnerWorkspace::for_transport(mode);
        }
        self.client_name = client_name;
        self.require_live = mode == crate::BridgeMode::LiveHandoff;
        self.stored_result_supported =
            mode == crate::BridgeMode::LocalSocket && stored_result_supported;
        self
    }

    pub fn runtime_commands_available(&self) -> bool {
        self.runtime_commands_supported
    }

    pub(super) fn stored_result_attached(&self, session_id: &str) -> bool {
        self.stored_result_supported && self.confirmed_attachment(session_id)
    }

    pub(super) fn confirmed_attachment(&self, session_id: &str) -> bool {
        self.pending_attach_id.is_none()
            && self.session_id.as_deref() == Some(session_id)
            && !self
                .pending_simple
                .iter()
                .any(|(_, _, kind)| matches!(kind, SimpleKind::Detach))
    }

    /// Record a fresh daemon capability probe for runtime commands.
    pub fn note_runtime_commands(&mut self, advertised: &[String]) {
        self.runtime_commands_supported = advertised.iter().any(|cap| cap == "runtime_commands");
        self.persistent_budget_supported = advertised
            .iter()
            .any(|cap| cap == jcode_harness_api::PERSISTENT_BUDGET_CAPABILITY);
    }

    /// Record the session set the daemon reported, plus any working
    /// directory it mentioned. Kept separate so both the attach probe and an
    /// explicit history request feed the same list.
    pub(in crate::translate) fn note_sessions(&mut self, event: &Value) {
        if let Some(all) = event["all_sessions"].as_array() {
            let listed: Vec<String> = all
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect();
            if !listed.is_empty() {
                self.known_sessions = listed;
            }
        }
        if let Some(dir) = event["working_dir"].as_str()
            && let Some(session_id) = event["session_id"].as_str()
        {
            self.session_dirs
                .insert(session_id.to_string(), dir.to_string());
        }
    }

    /// The session an unsolicited daemon event belongs to. The daemon can
    /// replay a pending event before the attach reply establishes this
    /// connection's identity, so fall back to the attach target.
    pub(in crate::translate) fn event_session_id(&self) -> String {
        if let Some(session_id) = &self.session_id {
            return session_id.clone();
        }
        if let Some((_, _, Some(target))) = &self.pending_attach_id {
            return target.clone();
        }
        String::new()
    }

    pub(in crate::translate) fn take_simple(
        &mut self,
        legacy_id: u64,
        kind: SimpleKind,
    ) -> Option<u64> {
        let index = self
            .pending_simple
            .iter()
            .position(|(id, _, k)| *id == legacy_id && *k == kind)?;
        Some(self.pending_simple.remove(index).1)
    }
}
