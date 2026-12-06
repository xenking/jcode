use serde::{Deserialize, Serialize};

/// SDK-owned session tool declaration. Parameters is a JSON schema object.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// Replaces the session SDK overlay. None inherits normal selection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionToolConfig {
    /// Session-only instructions owned by the configuring connection, not persisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_append: Option<String>,
    #[serde(default)]
    pub enabled: Option<Vec<String>>,
    #[serde(default)]
    pub disabled: Vec<String>,
    #[serde(default)]
    pub custom: Vec<SessionToolDefinition>,
}
