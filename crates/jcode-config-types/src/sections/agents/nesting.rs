use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NestingConfig {
    pub default_depth: u8,
    pub max_depth: u8,
    // TOML table keys are strings, including `[agents.nesting.level.1]`.
    pub level: BTreeMap<String, NestingLevel>,
}

impl Default for NestingConfig {
    fn default() -> Self {
        Self {
            default_depth: 1,
            max_depth: 3,
            level: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NestingLevel {
    pub profiles: Option<Vec<String>>,
    pub max_agents: Option<u16>,
    pub models: Option<Vec<String>>,
    pub effort_cap: Option<String>,
    pub requests: Option<u32>,
    pub runtime_secs: Option<u64>,
    pub cost_usd: Option<f64>,
    pub context_tokens: Option<u64>,
}

impl NestingConfig {
    /// Each level inherits unspecified fields from the preceding level.
    pub fn policy_at(&self, depth: u8) -> NestingLevel {
        let mut effective = NestingLevel::default();
        for level in (1..=depth).filter_map(|level| self.level.get(&level.to_string())) {
            effective.profiles = level.profiles.clone().or(effective.profiles);
            effective.max_agents = level.max_agents.or(effective.max_agents);
            effective.models = level.models.clone().or(effective.models);
            effective.effort_cap = level.effort_cap.clone().or(effective.effort_cap);
            effective.requests = level.requests.or(effective.requests);
            effective.runtime_secs = level.runtime_secs.or(effective.runtime_secs);
            effective.cost_usd = level.cost_usd.or(effective.cost_usd);
            effective.context_tokens = level.context_tokens.or(effective.context_tokens);
        }
        effective
    }
}

#[cfg(test)]
mod tests {
    use crate::AgentsConfig;

    #[test]
    fn nesting_defaults_off_and_levels_inherit_omitted_fields() {
        let old: AgentsConfig = toml::from_str("").expect("legacy agents config");
        assert!(old.nesting.is_none());

        let agents: AgentsConfig = toml::from_str(
            r#"
[nesting.level.1]
profiles = ["orchestrator"]
max_agents = 8
requests = 200

[nesting.level.2]
profiles = ["task"]
requests = 120
"#,
        )
        .expect("nesting config");
        let nesting = agents.nesting.expect("nesting configured");
        assert_eq!((nesting.default_depth, nesting.max_depth), (1, 3));
        let third = nesting.policy_at(3);
        assert_eq!(third.profiles, Some(vec!["task".into()]));
        assert_eq!(third.max_agents, Some(8));
        assert_eq!(third.requests, Some(120));
    }
}
