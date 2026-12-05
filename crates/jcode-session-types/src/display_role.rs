use crate::StoredMessage;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StoredDisplayRole {
    JarvisUser,
    /// A model-facing peer message that uses the same image presentation as a prompt.
    Swarm,
    System,
    BackgroundTask,
    FileActivity,
}

impl StoredMessage {
    /// Explicit notification roles exclude a message from user-turn accounting.
    /// Jarvis provenance affects presentation only, never the conversation role.
    pub fn has_context_display_role(&self) -> bool {
        matches!(
            self.display_role,
            Some(
                StoredDisplayRole::System
                    | StoredDisplayRole::BackgroundTask
                    | StoredDisplayRole::FileActivity
            )
        )
    }
}
