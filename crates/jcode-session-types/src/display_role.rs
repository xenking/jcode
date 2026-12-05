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

impl StoredDisplayRole {
    /// Whether this row is context, not a human turn boundary.
    pub fn is_context(self) -> bool {
        match self {
            Self::JarvisUser => false,
            Self::Swarm | Self::System | Self::BackgroundTask | Self::FileActivity => true,
        }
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
    }

    // Keep the base enum readable by the rollback binary. The extra field is
    // optional, and the old "swarm" enum value is still accepted on read.
    pub fn serialize<S: serde::Serializer>(
        role: &Option<StoredDisplayRole>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let swarm = *role == Some(StoredDisplayRole::Swarm);
        Fields {
            display_role: if swarm {
                Some(StoredDisplayRole::System)
            } else {
                *role
            },
            swarm_origin: swarm.then_some(true),
        }
        .serialize(serializer)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<StoredDisplayRole>, D::Error> {
        let fields = Fields::deserialize(deserializer)?;
        Ok(if fields.swarm_origin == Some(true) {
            Some(StoredDisplayRole::Swarm)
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
}
