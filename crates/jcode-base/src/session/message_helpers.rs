use super::*;

impl Session {
    pub fn add_tool_result(
        &mut self,
        content: impl Into<crate::message::SharedContent>,
        duration_ms: u64,
        codemode: Option<Box<jcode_session_types::CodemodeSummary>>,
        ask: Option<Box<jcode_session_types::AskRecord>>,
        memory: Option<Box<jcode_session_types::MemoryDisplay>>,
    ) -> String {
        self.add_tool_result_with_start(content, duration_ms, None, codemode, ask, memory)
    }

    /// A wall-clock start belongs to the same execution as the monotonic duration.
    /// Imported results and handoffs without a measured boundary leave it unset.
    pub fn add_tool_result_with_start(
        &mut self,
        content: impl Into<crate::message::SharedContent>,
        duration_ms: u64,
        tool_started_at_ms: Option<i64>,
        codemode: Option<Box<jcode_session_types::CodemodeSummary>>,
        ask: Option<Box<jcode_session_types::AskRecord>>,
        memory: Option<Box<jcode_session_types::MemoryDisplay>>,
    ) -> String {
        self.push_message(
            Role::User,
            content,
            MessageMeta {
                tool_started_at_ms,
                tool_duration_ms: Some(duration_ms),
                codemode,
                ask,
                memory,
                ..MessageMeta::default()
            },
        )
    }
}

pub(super) fn is_internal_system_reminder_message(message: &StoredMessage) -> bool {
    message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.trim_start()),
            _ => None,
        })
        .is_some_and(|text| text.starts_with("<system-reminder>"))
}

/// Single projection for sync, terminal history, prompt ordinals and turn
/// accounting. Never reinterpret model prose or labels attached to tool results.
pub(crate) fn display_role(message: &StoredMessage) -> &'static str {
    if let Some(role) = message.display_role {
        return role.rendered_role();
    }
    if message.role == Role::Assistant {
        return "assistant";
    }
    if let Some(text) = message.content.iter().find_map(|block| match block {
        ContentBlock::Text { text, .. } => Some(text.as_str()),
        _ => None,
    }) && let Some(role) = crate::message::legacy_display_role(text)
    {
        return role.rendered_role();
    }
    if is_scheduled_task_message(message) {
        "system"
    } else {
        "user"
    }
}

pub(crate) fn is_visible_conversation_message(message: &StoredMessage) -> bool {
    matches!(display_role(message), "user" | "jarvis_user" | "assistant")
        && !is_internal_system_reminder_message(message)
}

/// The initial session-context snapshot is provider-visible, but is not a turn.
pub fn is_initial_session_context_message(message: &StoredMessage) -> bool {
    message.role == Role::User
        && message.display_role == Some(StoredDisplayRole::System)
        && matches!(
            &message.content[..],
            [ContentBlock::Text { text, .. }] if text.starts_with(SESSION_CONTEXT_PREFIX)
        )
}

/// Recognize scheduler prompts persisted before they received an explicit
/// system display role. This keeps old sessions from treating them as user
/// prompts after resume.
pub fn is_scheduled_task_message(message: &StoredMessage) -> bool {
    message.role == Role::User
        && message.content.iter().any(|block| {
            matches!(block, ContentBlock::Text { text, .. } if text.trim_start().starts_with("[Scheduled task]\n"))
        })
}

pub fn derive_session_provider_key(provider_name: &str) -> Option<String> {
    let normalized_name = provider_name.trim().to_ascii_lowercase();
    if normalized_name == "jcode" {
        return Some("jcode".to_string());
    }

    if let Ok(runtime_provider) = jcode_env::var("JCODE_RUNTIME_PROVIDER") {
        let runtime_provider = runtime_provider.trim().to_ascii_lowercase();
        if !runtime_provider.is_empty() && runtime_provider != "openai-compatible" {
            return Some(runtime_provider);
        }
    }

    if let Ok(namespace) = jcode_env::var("JCODE_OPENROUTER_CACHE_NAMESPACE") {
        let namespace = namespace.trim().to_ascii_lowercase();
        if !namespace.is_empty() {
            return Some(namespace);
        }
    }

    if let Ok(active) = jcode_env::var("JCODE_ACTIVE_PROVIDER") {
        let active = active.trim().to_ascii_lowercase();
        if !active.is_empty() {
            return Some(active);
        }
    }

    let fallback = match normalized_name.as_str() {
        "anthropic" | "claude" | "claude cli" => "claude",
        "openai" => "openai",
        "github copilot" | "copilot" => "copilot",
        "openrouter" => "openrouter",
        "cursor" => "cursor",
        "gemini" => "gemini",
        "antigravity" => "antigravity",
        "" => return None,
        other => other,
    };

    Some(fallback.to_string())
}
