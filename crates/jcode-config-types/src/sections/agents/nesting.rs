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
    pub tool_calls: Option<u64>,
    pub cost_usd: Option<f64>,
    pub context_tokens: Option<u64>,
}

impl NestingLevel {
    /// One line for the owner's approval card. Lists only what is set.
    pub fn describe(&self) -> String {
        let names = |names: &[String]| names.join("/");
        let parts: Vec<String> = [
            self.max_agents.map(|n| format!("up to {n} agents")),
            self.profiles
                .as_deref()
                .filter(|p| !p.is_empty())
                .map(|p| format!("profiles {}", names(p))),
            self.models
                .as_deref()
                .filter(|m| !m.is_empty())
                .map(|m| format!("models {}", names(m))),
            self.effort_cap
                .as_deref()
                .map(|effort| format!("effort up to {effort}")),
            self.requests.map(|n| format!("{n} requests")),
            self.tool_calls.map(|n| format!("{n} tool calls")),
            self.runtime_secs.map(|secs| match secs {
                secs if secs >= 60 && secs % 60 == 0 => format!("{} min", secs / 60),
                secs => format!("{secs} s"),
            }),
            self.cost_usd.map(|usd| format!("${usd:.2}")),
            self.context_tokens
                .map(|tokens| format!("{tokens} context tokens")),
        ]
        .into_iter()
        .flatten()
        .collect();
        if parts.is_empty() {
            "no limits".to_owned()
        } else {
            parts.join(", ")
        }
    }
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
            effective.tool_calls = level.tool_calls.or(effective.tool_calls);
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
    fn level_description_lists_only_what_is_set() {
        let level = super::NestingLevel {
            profiles: Some(vec!["task".into(), "scout".into()]),
            max_agents: Some(4),
            requests: Some(200),
            tool_calls: Some(300),
            runtime_secs: Some(1800),
            cost_usd: Some(5.0),
            ..super::NestingLevel::default()
        };
        assert_eq!(
            level.describe(),
            "up to 4 agents, profiles task/scout, 200 requests, 300 tool calls, 30 min, $5.00"
        );
        assert_eq!(super::NestingLevel::default().describe(), "no limits");
    }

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
tool_calls = 300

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
        assert_eq!(third.tool_calls, Some(300));
    }
}
