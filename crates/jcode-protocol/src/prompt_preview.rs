//! Text-only owner prompt previews for history the client has not paged in.
use serde::{Deserialize, Serialize};

/// Most previews one response may carry.
pub const MAX_PROMPT_PREVIEWS: usize = 256;
/// Characters kept per preview. Hover cards show a few lines at most.
pub const PROMPT_PREVIEW_CHARS: usize = 600;

/// One owner turn, addressed by its session-wide ordinal (the same count as
/// `prompt_offset` in history pages).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptPreview {
    pub ordinal: usize,
    pub text: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// The turn is an answered ask rather than a typed prompt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ask: bool,
}
