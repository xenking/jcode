//! Runtime-backed commands, shared by all non-terminal clients.
use serde::{Deserialize, Serialize};

/// Commands executed by the attached runtime, never submitted as an agent prompt.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeCommand {
    BackgroundOutput,
    /// Read one verified UTF-8 result (at most 1 MiB) on the attached owner's
    /// socket. Arguments are the original call ID and its result handle.
    StoredResult,
    Mode,
    Skills,
    Context,
    Info,
    Cache,
    Memory,
    Swarm,
    Agents,
    SubagentModel,
    Autoreview,
    Autojudge,
    Transport,
    Fast,
    Telemetry,
    Subscription,
    Overnight,
    Productivity,
    UsageStats,
    Initiatives,
    Premium,
    ProviderTestCoverage,
    RefreshModelList,
    Continue,
    ResumeAll,
    Remote,
    ServerReload,
    Review,
    Judge,
    Subagent,
    Auth,
    Logout,
    /// Credential-free OAuth account usage for every routed account.
    Usage,
    /// Skill advice: `status`, `dismiss <id> [--mute]`, `mute`, `unmute`.
    /// Runs without the session lock, so it answers during a turn.
    SkillSuggestion,
    /// Read (no args) or replace (one JSON argument) the session's follow-up policy.
    FollowupPolicy,
    /// Read the attached worker's meters, or add positive amounts with
    /// `extend` followed by `tool_calls=N`, `runtime_secs=N` and/or `requests=N`.
    WorkerBudget,
    /// Read the attached ChatGPT session's budget (no arguments), set a
    /// whole number of minutes or reset with "default". Returns PersistentBudget.
    PersistentBudget,
}

/// Structured runtime data plus a human-readable rendering. Data is command
/// specific and additive. Clients must ignore unknown fields.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuntimeCommandOutput {
    pub session_id: String,
    pub command: RuntimeCommand,
    pub data: serde_json::Value,
    pub message: String,
}

pub const PERSISTENT_BUDGET_CAPABILITY: &str = "persistent_budget_v1";

/// Client clock for ChatGPT Persistent turns, separate from worker limits.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistentBudget {
    pub supported: bool,
    pub minutes: u16,
    pub default_minutes: u16,
    pub min_minutes: u16,
    pub max_minutes: u16,
}

impl PersistentBudget {
    pub fn new(minutes: Option<u16>) -> Self {
        use jcode_message_types::PersistentBudgets;
        Self {
            supported: minutes.is_some(),
            minutes: minutes.unwrap_or(PersistentBudgets::DEFAULT_MINUTES),
            default_minutes: PersistentBudgets::DEFAULT_MINUTES,
            min_minutes: PersistentBudgets::MIN_MINUTES,
            max_minutes: PersistentBudgets::MAX_MINUTES,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelRouteInfo {
    pub model: String,
    pub provider: String,
    pub api_method: String,
    pub available: bool,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speed_options: Vec<crate::SpeedOption>,
    /// Explicit effort values for this route, separate from the provider default.
    /// Missing means unknown. An empty list means no explicit choices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_efforts: Option<Vec<String>>,
    /// Tracked turns and prior picker selections, when supplied by the runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::ModelUsage>,
    /// The account the route runs on (`provider:label`), when it names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The account's resolved icon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

impl ModelRouteInfo {
    /// Draft-only defaults. Check PERSISTENT_BUDGET_CAPABILITY first. An attached
    /// session's current value comes from RuntimeCommand::PersistentBudget.
    pub fn persistent_budget(&self) -> Option<PersistentBudget> {
        let oauth = self.api_method == "openai-oauth"
            || self
                .api_method
                .strip_prefix("openai-oauth@")
                .is_some_and(|label| !label.is_empty());
        (self.available
            && oauth
            && self.provider.eq_ignore_ascii_case("openai")
            && self
                .reasoning_efforts
                .as_ref()
                .is_some_and(|levels| levels.iter().any(|e| e == "persistent")))
        .then(|| {
            PersistentBudget::new(Some(
                jcode_message_types::PersistentBudgets::DEFAULT_MINUTES,
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn persistent_budget_draft_requires_an_advertised_chatgpt_route() {
        let mut route: super::ModelRouteInfo = serde_json::from_value(serde_json::json!({
            "provider":"OpenAI","api_method":"openai-oauth@account",
            "model":"gpt-6.3-astra","available":true,"detail":"",
            "reasoning_efforts":["high", "persistent"]
        }))
        .unwrap();
        let budget = route.persistent_budget().unwrap();
        assert_eq!(
            (budget.min_minutes, budget.max_minutes, budget.minutes),
            (1, 1440, 1440)
        );
        route.api_method = "openai-api-key".into();
        assert!(route.persistent_budget().is_none());
        route.api_method = "openai-oauth".into();
        assert!(route.persistent_budget().is_some());
        route.available = false;
        assert!(route.persistent_budget().is_none());
        route.available = true;
        route.reasoning_efforts = None;
        assert!(route.persistent_budget().is_none());
        route.reasoning_efforts = Some(vec![]);
        assert!(route.persistent_budget().is_none());
    }
}
