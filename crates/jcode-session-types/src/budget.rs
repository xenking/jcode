use serde::{Deserialize, Serialize};

/// Policy for the initial grant, not a cap on individually approved extensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerBudgetConfig {
    pub worker_default_tool_calls: u64,
    pub worker_default_runtime_secs: u64,
    pub worker_budget_retry_secs: u32,
    pub worker_budget_escalate_secs: u32,
    pub worker_budget_timeout_secs: u32,
}

impl Default for WorkerBudgetConfig {
    fn default() -> Self {
        Self {
            worker_default_tool_calls: 600,
            worker_default_runtime_secs: 480 * 60,
            worker_budget_retry_secs: 30,
            worker_budget_escalate_secs: 30,
            worker_budget_timeout_secs: 60,
        }
    }
}

impl WorkerBudgetConfig {
    pub fn initial(self) -> super::SpawnLimits {
        super::SpawnLimits {
            tool_calls: nonzero(self.worker_default_tool_calls),
            runtime_secs: nonzero(self.worker_default_runtime_secs),
            ..Default::default()
        }
    }
}

fn nonzero(value: u64) -> Option<u64> {
    (value != 0).then_some(value)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetDelta {
    #[serde(skip_serializing_if = "is_zero")]
    pub requests: u32,
    pub tool_calls: u64,
    pub runtime_secs: u64,
}

impl BudgetDelta {
    pub const MAX_EXTENSION: Self = Self {
        requests: 600,
        tool_calls: 600,
        runtime_secs: 480 * 60,
    };

    pub fn fits(self, other: Self) -> bool {
        self.requests <= other.requests
            && self.tool_calls <= other.tool_calls
            && self.runtime_secs <= other.runtime_secs
    }
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests: Option<u32>,
    pub tool_calls: u64,
    pub delegated: BudgetDelta,
    pub warned: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetRequest {
    pub id: String,
    pub worker: String,
    pub coordinator: String,
    pub extra: BudgetDelta,
    pub reason: String,
    pub remaining_work: String,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct BudgetMeter {
    pub usage: BudgetDelta,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_limit: Option<u32>,
    pub tool_call_limit: Option<u64>,
    pub runtime_secs_limit: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BudgetAction {
    Request {
        extra: BudgetDelta,
        reason: String,
        remaining_work: String,
    },
    Decide {
        worker: String,
        request_id: String,
        decision: BudgetDecision,
    },
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BudgetWake<'a> {
    BudgetRequest {
        request: &'a BudgetRequest,
        #[serde(flatten)]
        meter: BudgetMeter,
    },
    BudgetDecision {
        request: &'a BudgetRequest,
        outcome: &'a BudgetDecision,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum BudgetDecision {
    Grant { extra: BudgetDelta },
    Deny { reason: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_count_round_trips_in_typed_grant() {
        let wire = serde_json::json!({"decision": "grant", "extra": {"requests": 2}});
        let grant: BudgetDecision = serde_json::from_value(wire).unwrap();
        assert_eq!(serde_json::to_value(grant).unwrap()["extra"]["requests"], 2);
    }
}
