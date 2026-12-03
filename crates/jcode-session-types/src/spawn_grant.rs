use serde::{Deserialize, Serialize};

/// Authority requested for a spawned session. The daemon persists only the
/// effective grant, after checking it against the spawner and server policy.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpawnGrant {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub modes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// None inherits the spawner's ceiling. An empty list allows no tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Denials carried from the spawner and profile even after config changes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_tools: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spawn: Option<SpawnRights>,
    #[serde(skip_serializing_if = "SpawnLimits::is_empty")]
    pub limits: SpawnLimits,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnRights {
    /// Additional generations this session may create.
    pub depth: u8,
    /// Live descendants this session may reserve.
    pub max_agents: u16,
    /// Empty inherits the spawner's allowed profiles.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<String>,
    /// Empty inherits the spawner's allowed model routes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpawnLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requests: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd_milli: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
}

impl SpawnLimits {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}
