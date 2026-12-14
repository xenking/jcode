//! In-place runtime recovery shared by server-owned remote commands.
use super::*;

impl Agent {
    pub(super) fn repair_missing_tool_outputs(&mut self) -> usize {
        self.repair_missing_tool_outputs_with(&|_| TOOL_OUTPUT_MISSING_TEXT.to_string(), true)
    }

    /// Recover the live server context without clearing history, changing the
    /// session ID, or moving work into a new laptop-owned session.
    pub(crate) fn recover_runtime_context(&mut self) -> Result<serde_json::Value> {
        // Re-scan the whole transcript, including old interrupted tool calls.
        self.reset_tool_output_tracking();
        let repaired = self.repair_missing_tool_outputs();
        let had_provider_session =
            self.provider_session_id.is_some() || self.session.provider_session_id().is_some();
        self.reset_provider_session();
        self.cache_tracker.reset();
        self.kv_cache_monitor.reset();
        self.tool_lock.unlock();
        let (compaction_message, compaction_started) = self.request_manual_compaction();
        self.persist_session_now()?;
        Ok(serde_json::json!({
            "session_id": self.session.id(),
            "repaired_tool_outputs": repaired,
            "provider_session_reset": had_provider_session,
            "compaction_started": compaction_started,
            "compaction_message": compaction_message,
            "history_preserved": true,
        }))
    }
}

/// The placeholder result for a tool call whose turn ended without a result.
///
/// Only a call this process began executing can honestly be called unfinished.
/// Any other call may never have started, or ran in an earlier process, so the
/// text states that its outcome is unknown instead of pretending it ran.
pub(super) fn ended_turn_tool_text(session_id: &str, tool_call_id: &str) -> String {
    if crate::tool::inflight::was_tool_started(session_id, tool_call_id) {
        "[Tool did not finish before the turn ended]".to_string()
    } else {
        "[No result was recorded for this tool call. This server never started it, so its outcome is unknown. Do not assume it ran or did not run.]"
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestProvider;
    #[async_trait::async_trait]
    impl Provider for TestProvider {
        async fn complete(
            &self,
            _: &[Message],
            _: &[ToolDefinition],
            _: &str,
            _: Option<&str>,
        ) -> Result<crate::provider::EventStream> {
            anyhow::bail!("sealing tool calls must not invoke the provider")
        }
        fn name(&self) -> &str {
            "ended-turn-test"
        }
        fn fork(&self) -> Arc<dyn Provider> {
            Arc::new(Self)
        }
    }

    fn agent_with_unanswered_calls(ids: &[&str]) -> Agent {
        let mut agent = Agent::build_base(
            Arc::new(TestProvider),
            Registry::empty(),
            Session::create_with_id(id::new_id("session_ended_turn_test"), None, None),
            None,
            HashSet::new(),
        );
        agent.add_message(
            Role::Assistant,
            ids.iter()
                .map(|id| ContentBlock::ToolUse {
                    id: (*id).into(),
                    name: "bash".into(),
                    input: serde_json::json!({"command": "true"}),
                    thought_signature: None,
                })
                .collect::<Vec<_>>(),
        );
        agent
    }

    fn result_text(agent: &Agent, id: &str) -> Option<String> {
        agent
            .session
            .iter_messages()
            .flat_map(|message| message.content.iter())
            .find_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } if tool_use_id == id => Some(content.clone()),
                _ => None,
            })
    }

    #[test]
    fn a_call_that_never_started_is_not_reported_as_unfinished() {
        let _env = crate::storage::lock_test_env();
        let mut agent =
            agent_with_unanswered_calls(&["ended_turn_started", "ended_turn_unstarted"]);
        drop(crate::tool::inflight::mark_tool_in_flight(
            agent.session.id(),
            "ended_turn_started",
        ));

        agent.seal_ended_turn_tools();

        assert_eq!(
            result_text(&agent, "ended_turn_started").as_deref(),
            Some("[Tool did not finish before the turn ended]"),
        );
        let unstarted = result_text(&agent, "ended_turn_unstarted").unwrap();
        assert!(unstarted.contains("never started it"), "{unstarted}");
        assert!(!unstarted.contains("did not finish"), "{unstarted}");
    }

    #[test]
    fn sealing_is_idempotent_for_calls_that_already_have_results() {
        let _env = crate::storage::lock_test_env();
        let mut agent = agent_with_unanswered_calls(&["ended_turn_twice"]);
        agent.seal_ended_turn_tools();
        let before = agent.session.message_count();
        agent.seal_ended_turn_tools();
        assert_eq!(agent.session.message_count(), before);
    }
}
