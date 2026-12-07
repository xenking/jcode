use crate::{StoredMessage, WakeKinds};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StoredDisplayRole {
    AutomaticWake(WakeKinds),
    JarvisUser,
    /// A model-facing peer message that uses the same image presentation as a prompt.
    Swarm,
    System,
    BackgroundTask,
    FileActivity,
    /// Tools skipped because a turn was interrupted. The model still reads the
    /// notice as user text; clients render it as a system row.
    InterruptionNotice,
}

impl StoredDisplayRole {
    /// Whether this row is context, not a human turn boundary.
    pub fn is_context(self) -> bool {
        match self {
            Self::JarvisUser => false,
            Self::AutomaticWake(_)
            | Self::Swarm
            | Self::System
            | Self::BackgroundTask
            | Self::FileActivity
            | Self::InterruptionNotice => true,
        }
    }

    pub fn wire_name(self) -> String {
        match self {
            Self::AutomaticWake(kinds) => return kinds.display_role(),
            Self::JarvisUser => "jarvis_user",
            Self::System | Self::Swarm => "system",
            Self::BackgroundTask => "background_task",
            Self::FileActivity => "file_activity",
            Self::InterruptionNotice => "interruption_notice",
        }
        .into()
    }

    /// The role clients receive in rendered history. Wake turns carry their
    /// reasons, so callers handle `AutomaticWake` before this method.
    pub fn rendered_role(self) -> &'static str {
        match self {
            Self::AutomaticWake(_) | Self::System | Self::Swarm => "system",
            Self::JarvisUser => "jarvis_user",
            Self::BackgroundTask => "background_task",
            Self::FileActivity => "file_activity",
            Self::InterruptionNotice => "interruption_notice",
        }
    }

    /// The short label session search shows for this role.
    pub fn search_label(self) -> &'static str {
        match self {
            Self::JarvisUser => "user",
            Self::AutomaticWake(_) | Self::System | Self::Swarm | Self::InterruptionNotice => {
                "system"
            }
            Self::BackgroundTask => "background",
            Self::FileActivity => "file_activity",
        }
    }
}

/// The model-facing notice written when an interruption skips remaining tools.
/// The model reads it as user text, so its wording is fixed; clients match the
/// parsed count rather than the string.
pub fn interruption_notice_text(skipped_tools: usize) -> String {
    format!("[User interrupted: {skipped_tools} remaining tool(s) skipped]")
}

/// Parse a notice written by [`interruption_notice_text`]. Sessions created
/// before the typed display role stored the same line as plain user text, so
/// this also recognizes those records.
#[allow(
    clippy::manual_ok_err,
    reason = "the swallowed-error ratchet rejects .ok() in production code"
)]
pub fn parse_interruption_notice(text: &str) -> Option<u32> {
    let inner = text
        .trim()
        .strip_prefix("[User interrupted: ")?
        .strip_suffix(" remaining tool(s) skipped]")?;
    match inner.trim().parse() {
        Ok(skipped) => Some(skipped),
        Err(_) => None,
    }
}

pub mod wire {
    use super::*;

    #[derive(Serialize, Deserialize)]
    struct Fields {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_role: Option<StoredDisplayRole>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        swarm_origin: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wake_kinds: Option<WakeKinds>,
        /// Rollback marker: older binaries read the base role as `system`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interruption_notice: Option<bool>,
    }

    // Keep the base enum readable by the rollback binary. The extra field is
    // optional, and the old "swarm" enum value is still accepted on read.
    pub fn serialize<S: serde::Serializer>(
        role: &Option<StoredDisplayRole>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let swarm = *role == Some(StoredDisplayRole::Swarm);
        let interruption = *role == Some(StoredDisplayRole::InterruptionNotice);
        let wake_kinds = match role {
            Some(StoredDisplayRole::AutomaticWake(kinds)) => Some(*kinds),
            _ => None,
        };
        Fields {
            display_role: if swarm || interruption || wake_kinds.is_some() {
                Some(StoredDisplayRole::System)
            } else {
                *role
            },
            swarm_origin: swarm.then_some(true),
            wake_kinds,
            interruption_notice: interruption.then_some(true),
        }
        .serialize(serializer)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<StoredDisplayRole>, D::Error> {
        let fields = Fields::deserialize(deserializer)?;
        Ok(if fields.interruption_notice == Some(true) {
            Some(StoredDisplayRole::InterruptionNotice)
        } else if fields.swarm_origin == Some(true) {
            Some(StoredDisplayRole::Swarm)
        } else if let Some(kinds) = fields.wake_kinds {
            Some(StoredDisplayRole::AutomaticWake(kinds))
        } else {
            fields.display_role
        })
    }
}

impl StoredMessage {
    /// Explicit notification roles exclude a message from user-turn accounting.
    /// Jarvis provenance affects presentation only, never the conversation role.
    pub fn has_context_display_role(&self) -> bool {
        self.display_role.is_some_and(StoredDisplayRole::is_context)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The display-role part of the 28f86fc14 snapshot/journal schema.
    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(rename_all = "snake_case")]
    enum BaseDisplayRole {
        JarvisUser,
        System,
        BackgroundTask,
        FileActivity,
    }

    #[derive(Deserialize)]
    struct BaseStoredMessage {
        id: String,
        content: Vec<BaseContentBlock>,
        #[serde(default)]
        display_role: Option<BaseDisplayRole>,
    }

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum BaseContentBlock {
        Text { text: String },
        Image { media_type: String, data: String },
    }

    #[test]
    fn legacy_swarm_role_rewrites_for_rollback() {
        let stored: StoredMessage = serde_json::from_str(
            r#"{"id":"dm","role":"user","content":[{"type":"text","text":"DM from sloth: look"},{"type":"image","media_type":"image/png","data":"aW1hZ2U="}],"display_role":"swarm"}"#,
        )
        .unwrap();
        assert_eq!(stored.display_role, Some(StoredDisplayRole::Swarm));
        let encoded = serde_json::to_string(&stored).unwrap();
        let base: BaseStoredMessage = serde_json::from_str(&encoded).unwrap();
        assert_eq!(base.id, "dm");
        assert_eq!(base.display_role, Some(BaseDisplayRole::System));
        assert_eq!(
            base.content,
            [
                BaseContentBlock::Text {
                    text: "DM from sloth: look".into()
                },
                BaseContentBlock::Image {
                    media_type: "image/png".into(),
                    data: "aW1hZ2U=".into()
                },
            ]
        );
        assert!(encoded.contains(r#""swarm_origin":true"#));
        let restored: StoredMessage = serde_json::from_str(&encoded).unwrap();
        assert_eq!(restored.display_role, Some(StoredDisplayRole::Swarm));
    }

    #[test]
    fn interruption_notice_roundtrips_with_rollback_safe_role() {
        let stored: StoredMessage = serde_json::from_str(
            r#"{"id":"skip","role":"user","content":[{"type":"text","text":"[User interrupted: 2 remaining tool(s) skipped]"}],"display_role":"interruption_notice"}"#,
        )
        .unwrap();
        assert!(stored.has_context_display_role());
        assert_eq!(
            stored.display_role,
            Some(StoredDisplayRole::InterruptionNotice)
        );
        let encoded = serde_json::to_string(&stored).unwrap();
        let base: BaseStoredMessage = serde_json::from_str(&encoded).unwrap();
        assert_eq!(base.display_role, Some(BaseDisplayRole::System));
        let restored: StoredMessage = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            restored.display_role,
            Some(StoredDisplayRole::InterruptionNotice)
        );
    }

    #[test]
    fn automatic_wake_roundtrips_with_rollback_safe_role() {
        let stored: StoredMessage = serde_json::from_str(
            r#"{"id":"wake","role":"user","content":[],"display_role":{"automatic_wake":2}}"#,
        )
        .unwrap();
        assert!(stored.has_context_display_role());
        assert_eq!(stored.display_role.unwrap().wire_name(), "wake:2");
        let encoded = serde_json::to_string(&stored).unwrap();
        let base: BaseStoredMessage = serde_json::from_str(&encoded).unwrap();
        assert_eq!(base.display_role, Some(BaseDisplayRole::System));
        let restored: StoredMessage = serde_json::from_str(&encoded).unwrap();
        assert_eq!(restored.display_role, stored.display_role);
    }

    #[test]
    fn interruption_notice_text_roundtrips_and_ignores_other_rows() {
        let text = interruption_notice_text(3);
        assert_eq!(parse_interruption_notice(&text), Some(3));
        assert_eq!(
            parse_interruption_notice("  [User interrupted: 1 remaining tool(s) skipped]  "),
            Some(1)
        );
        assert_eq!(
            parse_interruption_notice("[User interrupted: many remaining tool(s) skipped]"),
            None
        );
        assert_eq!(parse_interruption_notice("plain prompt"), None);
    }
}
