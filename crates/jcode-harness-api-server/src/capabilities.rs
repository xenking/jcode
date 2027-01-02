//! What the legacy daemon advertised on a connection, and the capability list
//! the bridge announces to its API client in `hello_ok`.
//!
//! The flags are private on purpose: callers ask a named question
//! ("does the daemon route accounts?") instead of reading a bool they could
//! also write, and the `hello_ok` list is derived from the same flags so the
//! two can never disagree.

use jcode_harness_api::{
    AGENT_MESSAGES_CAPABILITY, AGENT_MESSAGES_RECIPIENT_SWARM_CAPABILITY,
    BACKGROUND_TASKS_CAPABILITY, CONTEXT_BREAKDOWN_CAPABILITY, DESKTOP_STATE_CAPABILITY,
    FILE_ATTACHMENTS_CAPABILITY, ROUTE_PIN_CAPABILITY, ROUTING_CAPABILITY, SHAKE_TOOLS_CAPABILITY,
    SIDE_QUESTIONS_CAPABILITY, TRANSCRIBE_CAPABILITY, USAGE_STATS_CAPABILITY,
};

use jcode_session_types::routing::ROUTE_PIN_SETTINGS_CAPABILITY;

/// A daemon snapshot. Missing capabilities are not permanent rejections: a
/// probe that timed out leaves a flag unset until [`Self::note_runtime_commands`]
/// rechecks it.
#[derive(Debug, Clone, Default)]
pub struct DaemonCapabilities {
    user_connections: bool,
    runtime_commands: bool,
    worker_budget: bool,
    persistent_budget: bool,
    session_tools: bool,
    session_tool_policy: bool,
    session_followup_policy: bool,
    agent_started_session: bool,
    context_breakdown: bool,
    shake_tools: bool,
    force_stop_turn: bool,
    session_close: bool,
    history_row_ids: bool,
    history_trace: bool,
    history_attachments: bool,
    agent_messages: bool,
    agent_messages_recipient_swarm: bool,
    soft_interrupt_ids: bool,
    queued_prompts: bool,
    queued_prompt_fifo: bool,
    file_attachments: bool,
    reply_attachments: bool,
    queued_prompt_batch_interrupt: bool,
    queued_prompt_mutations: bool,
    queued_prompt_editing: bool,
    queued_model_switch: bool,
    queued_prompt_active_skill: bool,
    queued_skill_invocation: bool,
    queued_prompt_author: bool,
    bounded_history: bool,
    clean_history: bool,
    prompt_previews: bool,
    ask_response_images: bool,
    ask_live_cards: bool,
    client_asks: bool,
    background_tasks: bool,
    routing: bool,
    route_pin: bool,
    route_pin_settings: bool,
    side_questions: bool,
    desktop_state: bool,
    desktop_splits: bool,
    desktop_activity: bool,
    usage_stats: bool,
    transcription: bool,
}

impl DaemonCapabilities {
    pub fn from_daemon(advertised: &[String]) -> Self {
        let has = |name: &str| advertised.iter().any(|cap| cap == name);
        Self {
            user_connections: has("session_connections"),
            runtime_commands: has("runtime_commands"),
            worker_budget: has("worker_budget_v1"),
            persistent_budget: has(jcode_harness_api::PERSISTENT_BUDGET_CAPABILITY),
            session_tools: has("session_tools"),
            session_tool_policy: has("session_tool_policy"),
            session_followup_policy: has("session_followup_policy"),
            agent_started_session: has("agent_started_session_v1"),
            context_breakdown: has(CONTEXT_BREAKDOWN_CAPABILITY),
            shake_tools: has(SHAKE_TOOLS_CAPABILITY),
            force_stop_turn: has("force_stop_turn_v1"),
            session_close: has(jcode_harness_api::SESSION_CLOSE_CAPABILITY),
            history_row_ids: has(jcode_harness_api::HISTORY_ROW_IDS_CAPABILITY),
            history_trace: has("bounded_history_v1")
                && has(jcode_harness_api::HISTORY_ROW_IDS_CAPABILITY)
                && has(jcode_harness_api::history_trace::HISTORY_TRACE_CAPABILITY),
            history_attachments: has("bounded_history_v1")
                && has(jcode_harness_api::HISTORY_ROW_IDS_CAPABILITY)
                && has(jcode_session_types::HISTORY_ATTACHMENTS_CAPABILITY),
            agent_messages: has(AGENT_MESSAGES_CAPABILITY),
            agent_messages_recipient_swarm: has(AGENT_MESSAGES_CAPABILITY)
                && has(AGENT_MESSAGES_RECIPIENT_SWARM_CAPABILITY),
            soft_interrupt_ids: has("soft_interrupt_ids"),
            queued_prompts: has("queued_prompts"),
            queued_prompt_fifo: has("queued_prompt_fifo_v1"),
            file_attachments: has(FILE_ATTACHMENTS_CAPABILITY),
            reply_attachments: has(jcode_harness_api::REPLY_ATTACHMENTS_CAPABILITY),
            queued_prompt_batch_interrupt: has("queued_prompt_batch_interrupt_v1"),
            queued_prompt_mutations: has("queued_prompt_mutations_v1"),
            queued_prompt_editing: has("queued_prompt_editing"),
            queued_model_switch: has("queued_model_switch_v1"),
            queued_prompt_active_skill: has("queued_prompt_active_skill"),
            queued_skill_invocation: has("queued_skill_invocation_v1"),
            queued_prompt_author: has("queued_prompt_author_v1"),
            bounded_history: has("bounded_history_v1"),
            clean_history: has("bounded_history_v1") && has("clean_history_v1"),
            prompt_previews: has("prompt_previews_v1"),
            ask_response_images: has("ask_response_images"),
            ask_live_cards: has("ask_live_cards"),
            client_asks: has("client_asks"),
            background_tasks: has(BACKGROUND_TASKS_CAPABILITY),
            routing: has(ROUTING_CAPABILITY),
            route_pin: has(ROUTE_PIN_CAPABILITY),
            route_pin_settings: has(ROUTE_PIN_CAPABILITY) && has(ROUTE_PIN_SETTINGS_CAPABILITY),
            side_questions: has(SIDE_QUESTIONS_CAPABILITY),
            desktop_state: has(DESKTOP_STATE_CAPABILITY),
            desktop_activity: has(DESKTOP_STATE_CAPABILITY)
                && has(jcode_session_types::desktop_state::DESKTOP_ACTIVITY_CAPABILITY),
            desktop_splits: has(DESKTOP_STATE_CAPABILITY)
                && has(jcode_session_types::desktop_state::DESKTOP_SPLITS_CAPABILITY),
            usage_stats: has(USAGE_STATS_CAPABILITY),
            transcription: false,
        }
    }

    /// The bridge itself, not the daemon, runs transcription, so the host
    /// reports whether it installed a backend.
    pub fn with_transcription(mut self, available: bool) -> Self {
        self.transcription = available;
        self
    }

    pub fn desktop_activity(&self) -> bool {
        self.desktop_activity
    }

    pub fn desktop_state(&self) -> bool {
        self.desktop_state
    }

    pub fn agent_started_session(&self) -> bool {
        self.agent_started_session
    }

    pub fn usage_stats(&self) -> bool {
        self.usage_stats
    }

    pub fn user_connections(&self) -> bool {
        self.user_connections
    }

    pub fn runtime_commands(&self) -> bool {
        self.runtime_commands
    }

    pub fn session_tools(&self) -> bool {
        self.session_tools
    }

    pub fn session_tool_policy(&self) -> bool {
        self.session_tool_policy
    }

    pub fn persistent_budget(&self) -> bool {
        self.runtime_commands && self.persistent_budget
    }

    pub fn session_followup_policy(&self) -> bool {
        self.session_followup_policy
    }

    pub fn context_breakdown(&self) -> bool {
        self.context_breakdown
    }

    pub fn shake_tools(&self) -> bool {
        self.shake_tools
    }

    pub fn force_stop_turn(&self) -> bool {
        self.force_stop_turn
    }

    pub fn session_close(&self) -> bool {
        self.session_close
    }

    pub fn history_row_ids(&self) -> bool {
        self.history_row_ids
    }

    pub fn agent_messages(&self) -> bool {
        self.agent_messages
    }

    pub fn agent_messages_recipient_swarm(&self) -> bool {
        self.agent_messages_recipient_swarm
    }

    pub fn soft_interrupt_ids(&self) -> bool {
        self.soft_interrupt_ids
    }

    pub fn queued_prompts(&self) -> bool {
        self.queued_prompts
    }

    pub fn queued_prompt_fifo(&self) -> bool {
        self.queued_prompt_fifo
    }

    pub fn file_attachments(&self) -> bool {
        self.file_attachments
    }

    pub fn reply_attachments(&self) -> bool {
        self.reply_attachments
    }

    pub fn history_attachments(&self) -> bool {
        self.history_attachments
    }

    pub fn queued_prompt_batch_interrupt(&self) -> bool {
        self.queued_prompt_batch_interrupt
    }

    pub fn queued_prompt_mutations(&self) -> bool {
        self.queued_prompt_mutations
    }

    pub fn queued_prompt_editing(&self) -> bool {
        self.queued_prompt_editing
    }

    pub fn queued_prompt_active_skill(&self) -> bool {
        self.queued_prompt_active_skill
    }

    pub fn queued_skill_invocation(&self) -> bool {
        self.queued_skill_invocation
    }

    pub fn bounded_history(&self) -> bool {
        self.bounded_history
    }

    pub fn client_asks(&self) -> bool {
        self.client_asks
    }

    pub fn background_tasks(&self) -> bool {
        self.background_tasks
    }

    pub fn routing(&self) -> bool {
        self.routing
    }

    pub fn side_questions(&self) -> bool {
        self.side_questions
    }

    /// Recheck runtime-command support from a fresh probe.
    pub fn note_runtime_commands(&mut self, advertised: &[String]) {
        self.runtime_commands = advertised.iter().any(|cap| cap == "runtime_commands");
    }

    /// The `hello_ok` capability list: the bridge's own features, then the
    /// daemon features that pass through to the API client.
    pub fn hello_capabilities(&self, openrig_host_cap: Option<String>) -> Vec<String> {
        let passthrough = [
            (self.user_connections, "session_connections"),
            (self.runtime_commands, "runtime_commands"),
            (self.runtime_commands, "skill_message_v1"),
            (
                self.runtime_commands && self.worker_budget,
                "worker_budget_v1",
            ),
            (
                self.persistent_budget(),
                jcode_harness_api::PERSISTENT_BUDGET_CAPABILITY,
            ),
            (self.session_tools, "session_tools"),
            (self.session_tool_policy, "session_tool_policy"),
            (self.session_followup_policy, "session_followup_policy"),
            (self.agent_started_session, "agent_started_session_v1"),
            (self.context_breakdown, CONTEXT_BREAKDOWN_CAPABILITY),
            (self.shake_tools, SHAKE_TOOLS_CAPABILITY),
            (self.force_stop_turn, "force_stop_turn_v1"),
            (
                self.session_close,
                jcode_harness_api::SESSION_CLOSE_CAPABILITY,
            ),
            (
                self.history_row_ids,
                jcode_harness_api::HISTORY_ROW_IDS_CAPABILITY,
            ),
            (
                self.history_trace,
                jcode_harness_api::history_trace::HISTORY_TRACE_CAPABILITY,
            ),
            (
                self.history_attachments,
                jcode_session_types::HISTORY_ATTACHMENTS_CAPABILITY,
            ),
            (self.agent_messages, AGENT_MESSAGES_CAPABILITY),
            (
                self.agent_messages_recipient_swarm,
                AGENT_MESSAGES_RECIPIENT_SWARM_CAPABILITY,
            ),
            (self.queued_prompts, "queued_prompts"),
            (self.queued_prompt_fifo, "queued_prompt_fifo_v1"),
            (self.file_attachments, FILE_ATTACHMENTS_CAPABILITY),
            (
                self.reply_attachments,
                jcode_harness_api::REPLY_ATTACHMENTS_CAPABILITY,
            ),
            (
                self.queued_prompt_batch_interrupt,
                "queued_prompt_batch_interrupt_v1",
            ),
            (self.queued_prompt_mutations, "queued_prompt_mutations_v1"),
            (self.queued_prompt_editing, "queued_prompt_editing"),
            (self.queued_model_switch, "queued_model_switch_v1"),
            (
                self.queued_prompt_active_skill,
                "queued_prompt_active_skill",
            ),
            (self.queued_prompt_author, "queued_prompt_author_v1"),
            (self.queued_skill_invocation, "queued_skill_invocation_v1"),
            (self.bounded_history, "bounded_history_v1"),
            (self.clean_history, "clean_history_v1"),
            (self.prompt_previews, "prompt_previews_v1"),
            (self.ask_response_images, "ask_response_images"),
            (self.ask_live_cards, "ask_live_cards"),
            (self.client_asks, "client_asks"),
            (self.background_tasks, BACKGROUND_TASKS_CAPABILITY),
            (self.side_questions, SIDE_QUESTIONS_CAPABILITY),
            (self.routing, ROUTING_CAPABILITY),
            (self.route_pin, ROUTE_PIN_CAPABILITY),
            (self.route_pin_settings, ROUTE_PIN_SETTINGS_CAPABILITY),
            (self.desktop_state, DESKTOP_STATE_CAPABILITY),
            (
                self.desktop_activity,
                jcode_session_types::desktop_state::DESKTOP_ACTIVITY_CAPABILITY,
            ),
            (
                self.desktop_splits,
                jcode_session_types::desktop_state::DESKTOP_SPLITS_CAPABILITY,
            ),
            (self.usage_stats, USAGE_STATS_CAPABILITY),
            (self.transcription, TRANSCRIBE_CAPABILITY),
            (self.soft_interrupt_ids, "soft_interrupt_ids"),
            (self.soft_interrupt_ids, "background_tool_result"),
        ];
        BRIDGE_CAPABILITIES
            .into_iter()
            .map(str::to_string)
            .chain(openrig_host_cap)
            .chain(
                passthrough
                    .into_iter()
                    .filter(|(on, _)| *on)
                    .map(|(_, name)| name.to_string()),
            )
            .collect()
    }
}

const BRIDGE_CAPABILITIES: [&str; 24] = [
    "sessions",
    jcode_harness_api::RESOLVE_SESSIONS_CAPABILITY,
    "draft_model_catalog",
    jcode_harness_api::DRAFT_SKILLS_CAPABILITY,
    "bridge_lifecycle_v1",
    "peer_user_message_v1",
    "streaming",
    "text_framing",
    "turn_stop_reasons",
    "side_panel",
    "persisted_session_discovery",
    "runtime_info",
    "api_key_provisioning",
    "auth_changed_notification",
    "usage_invalidation",
    "session_archive",
    "session_retention",
    "session_files",
    jcode_harness_api::FILE_REFERENCES_CAPABILITY,
    "session_fork",
    "session_search",
    "todo_state",
    "todo_state_pending_swarm_await_v1",
    "memory_events",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_pin_settings_follow_the_daemon_only_for_exact_pins() {
        let advertised = |caps: &[&str]| {
            DaemonCapabilities::from_daemon(&caps.iter().map(|s| s.to_string()).collect::<Vec<_>>())
                .hello_capabilities(None)
                .iter()
                .any(|cap| cap == ROUTE_PIN_SETTINGS_CAPABILITY)
        };
        assert!(!advertised(&[ROUTE_PIN_SETTINGS_CAPABILITY]));
        assert!(!advertised(&[ROUTE_PIN_CAPABILITY]));
        assert!(advertised(&[
            ROUTE_PIN_CAPABILITY,
            ROUTE_PIN_SETTINGS_CAPABILITY
        ]));
    }

    #[test]
    fn persistent_budget_is_advertised_only_by_a_capable_runtime() {
        use jcode_harness_api::PERSISTENT_BUDGET_CAPABILITY as CAP;
        for (caps, expected) in [
            (vec!["runtime_commands"], false),
            (vec![CAP], false),
            (vec![CAP, "runtime_commands"], true),
        ] {
            let daemon = DaemonCapabilities::from_daemon(
                &caps.into_iter().map(String::from).collect::<Vec<_>>(),
            );
            assert_eq!(
                daemon.hello_capabilities(None).iter().any(|cap| cap == CAP),
                expected
            );
        }
    }

    #[test]
    fn worker_budget_requires_a_capable_runtime_on_the_attached_host() {
        for (capabilities, expected) in [
            (vec!["runtime_commands"], false),
            (vec!["worker_budget_v1"], false),
            (vec!["worker_budget_v1", "runtime_commands"], true),
        ] {
            let daemon = DaemonCapabilities::from_daemon(
                &capabilities
                    .into_iter()
                    .map(String::from)
                    .collect::<Vec<_>>(),
            );
            assert_eq!(
                daemon
                    .hello_capabilities(None)
                    .iter()
                    .any(|cap| cap == "worker_budget_v1"),
                expected
            );
        }
    }

    #[test]
    fn prompt_previews_require_a_capable_daemon() {
        let named = |names: &[&str]| {
            DaemonCapabilities::from_daemon(
                &names.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )
            .hello_capabilities(None)
        };
        assert!(!named(&["bounded_history_v1"]).contains(&"prompt_previews_v1".into()));
        assert!(!named(&["bounded_history_v1"]).contains(&"clean_history_v1".into()));
        assert!(!named(&["clean_history_v1"]).contains(&"clean_history_v1".into()));
        assert!(
            named(&["bounded_history_v1", "clean_history_v1"]).contains(&"clean_history_v1".into())
        );
        assert!(named(&["prompt_previews_v1"]).contains(&"prompt_previews_v1".into()));
    }

    #[test]
    fn session_close_requires_daemon_advertisement() {
        let named = |names: &[&str]| {
            DaemonCapabilities::from_daemon(
                &names.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )
            .hello_capabilities(None)
        };
        assert!(!named(&[]).contains(&"session_close".into()));
        assert!(named(&["session_close"]).contains(&"session_close".into()));
    }

    #[test]
    fn history_row_ids_requires_daemon_advertisement() {
        let named = |names: &[&str]| {
            DaemonCapabilities::from_daemon(
                &names.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )
            .hello_capabilities(None)
        };
        assert!(!named(&[]).contains(&"history_row_ids".into()));
        assert!(named(&["history_row_ids"]).contains(&"history_row_ids".into()));
    }

    #[test]
    fn history_trace_and_attachments_need_raw_pages_and_stable_ids() {
        let named = |names: &[&str]| {
            DaemonCapabilities::from_daemon(
                &names.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )
            .hello_capabilities(None)
        };
        for cap in [
            jcode_harness_api::history_trace::HISTORY_TRACE_CAPABILITY,
            jcode_session_types::HISTORY_ATTACHMENTS_CAPABILITY,
        ] {
            assert!(!named(&[cap]).contains(&cap.into()));
            assert!(!named(&["bounded_history_v1", cap]).contains(&cap.into()));
            assert!(named(&["bounded_history_v1", "history_row_ids", cap]).contains(&cap.into()));
        }
    }

    #[test]
    fn hello_capabilities_follow_the_daemon_snapshot() {
        let none = DaemonCapabilities::from_daemon(&[]);
        assert_eq!(
            none.hello_capabilities(None).len(),
            BRIDGE_CAPABILITIES.len()
        );

        let daemon = DaemonCapabilities::from_daemon(&[
            "runtime_commands".to_string(),
            "soft_interrupt_ids".to_string(),
        ]);
        let hello = daemon.hello_capabilities(Some("openrig_self_host_id=x".to_string()));
        let tail: Vec<_> = hello[BRIDGE_CAPABILITIES.len()..]
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(
            tail,
            [
                "openrig_self_host_id=x",
                "runtime_commands",
                "skill_message_v1",
                "soft_interrupt_ids",
                "background_tool_result",
            ]
        );
    }

    #[test]
    fn runtime_commands_can_be_rechecked() {
        let mut daemon = DaemonCapabilities::default();
        assert!(!daemon.runtime_commands());
        daemon.note_runtime_commands(&["runtime_commands".to_string()]);
        assert!(daemon.runtime_commands());
    }
}
