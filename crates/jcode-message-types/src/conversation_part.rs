use crate::{ContentBlock, Role};

/// One class of conversation content in the context breakdown.
///
/// The rule that maps a block to a class lives in [`conversation_part`] so the
/// total, the sub-rows and the tests cannot disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationPart {
    ToolResults,
    /// Replayed thinking and opaque reasoning state billed as input.
    Reasoning,
    /// Tool call arguments and their framing.
    ToolCalls,
    AssistantText,
    UserMessages,
    /// Injected `<system-reminder>` context that is not a user turn.
    Reminders,
    /// Inline media, including video. The wire name remains `images`.
    Images,
    /// Provider-native items replayed verbatim (for example search calls).
    ProviderNative,
}

impl ConversationPart {
    pub const ALL: [Self; 8] = [
        Self::ToolResults,
        Self::Reasoning,
        Self::ToolCalls,
        Self::AssistantText,
        Self::UserMessages,
        Self::Reminders,
        Self::Images,
        Self::ProviderNative,
    ];

    pub fn index(self) -> usize {
        match self {
            Self::ToolResults => 0,
            Self::Reasoning => 1,
            Self::ToolCalls => 2,
            Self::AssistantText => 3,
            Self::UserMessages => 4,
            Self::Reminders => 5,
            Self::Images => 6,
            Self::ProviderNative => 7,
        }
    }
}

/// The one classification rule for a conversation content block.
///
/// `injected_reminder` marks a user-role message that the harness injected
/// (a system reminder), as opposed to a real user turn.
pub fn conversation_part(
    role: Role,
    block: &ContentBlock,
    injected_reminder: bool,
) -> ConversationPart {
    match block {
        ContentBlock::Image { .. } | ContentBlock::Video { .. } => ConversationPart::Images,
        ContentBlock::ToolResult { .. } | ContentBlock::ToolReference { .. } => {
            ConversationPart::ToolResults
        }
        ContentBlock::ToolUse { .. } => ConversationPart::ToolCalls,
        ContentBlock::Reasoning { .. }
        | ContentBlock::ReasoningTrace { .. }
        | ContentBlock::AnthropicThinking { .. }
        | ContentBlock::OpenAIReasoning { .. }
        | ContentBlock::OpenAICompaction { .. } => ConversationPart::Reasoning,
        ContentBlock::ProviderNative { .. } => ConversationPart::ProviderNative,
        ContentBlock::Text { .. } => match role {
            Role::Assistant => ConversationPart::AssistantText,
            Role::User if injected_reminder => ConversationPart::Reminders,
            Role::User => ConversationPart::UserMessages,
        },
        ContentBlock::Unknown => match role {
            Role::Assistant => ConversationPart::AssistantText,
            Role::User => ConversationPart::UserMessages,
        },
    }
}
