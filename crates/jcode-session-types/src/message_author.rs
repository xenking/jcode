use serde::{Deserialize, Serialize};

/// The delivery path that supplied a message. This is display metadata, not
/// evidence of a human approval or an authenticated identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MessageAuthor {
    Human,
    Agent { session: String },
    Automation { source: String },
}

impl MessageAuthor {
    pub fn label(&self) -> Option<String> {
        match self {
            Self::Human => None,
            Self::Agent { session } => Some(format!("Agent {session}")),
            Self::Automation { source } => Some(format!("Automation {source}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StoredMessage;
    use jcode_message_types::ContentBlock;

    #[test]
    fn automation_message_is_identified_to_the_model() {
        let stored: StoredMessage = serde_json::from_value(serde_json::json!({
            "id": "m1", "role": "user",
            "content": [{"type": "text", "text": "go"}],
            "author": {"kind": "automation", "source": "review-hub"}
        }))
        .unwrap();
        let projected = stored.to_provider_message();
        assert!(
            matches!(&projected.content[0], ContentBlock::Text { text, .. }
            if text == "[Automation review-hub, not human input]\ngo")
        );
        assert_eq!(
            stored.author,
            Some(MessageAuthor::Automation {
                source: "review-hub".into()
            })
        );
    }
}
