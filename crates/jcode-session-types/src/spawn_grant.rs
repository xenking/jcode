use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkerIsolation {
    #[default]
    Shared,
    Worktree,
    ReadOnly,
}

impl WorkerIsolation {
    pub fn is_shared(&self) -> bool {
        *self == Self::Shared
    }
}

impl std::fmt::Display for WorkerIsolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Shared => "shared",
            Self::Worktree => "worktree",
            Self::ReadOnly => "read-only",
        })
    }
}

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
    /// Set by the daemon when defaults add only a budget to an ordinary worker.
    #[serde(skip_serializing)]
    pub budget_only: bool,
    /// Derived by the daemon at admission, never trusted as caller input.
    #[serde(skip_serializing_if = "SpawnModelPolicy::is_empty")]
    pub model_policy: SpawnModelPolicy,
}

impl SpawnGrant {
    /// Project spawn admission onto the policy format known by older builds.
    pub fn persisted_policy(&self) -> Option<Self> {
        if self.budget_only {
            return None;
        }
        let mut policy = self.clone();
        policy.limits.tool_calls = None;
        Some(policy)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpawnModelPolicy {
    /// Every list must match, so overlapping route prefixes still intersect correctly.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub route_allowlists: Vec<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort_cap: Option<String>,
}

impl SpawnModelPolicy {
    pub fn is_empty(&self) -> bool {
        self.route_allowlists.is_empty() && self.effort_cap.is_none()
    }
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

/// Parameters an attached owner can change without replacing a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnGrantEdit {
    pub rights: SpawnRights,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_secs: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpawnLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requests: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<u64>,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_call_budget_is_a_distinct_spawn_wire_limit() {
        let wire = serde_json::json!({"requests": 2, "tool_calls": 6, "runtime_secs": 60});
        let limits: SpawnLimits = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(limits).unwrap(), wire);
        let grant = SpawnGrant {
            limits,
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(grant.persisted_policy()).unwrap(),
            serde_json::json!({
                "limits": {"requests": 2, "runtime_secs": 60}
            })
        );
        assert!(
            SpawnGrant {
                budget_only: true,
                ..grant
            }
            .persisted_policy()
            .is_none()
        );
    }
}
