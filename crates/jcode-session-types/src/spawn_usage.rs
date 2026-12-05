use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpawnUsage {
    pub requests: u64,
    pub prompt_tokens: u64,
    pub output_tokens: u64,
    pub known_cost_usd_micros: u64,
    pub unknown_cost_attempts: u64,
    /// Requests reserved before dispatch whose usage is not booked yet. One left
    /// over when the next round starts was interrupted, possibly after billing.
    pub unsettled_attempts: u64,
    pub stopped_by: Option<SpawnLimitKind>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmUsage {
    pub own: SpawnUsage,
    pub subtree: SpawnUsage,
}

impl std::fmt::Display for SwarmUsage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let own = self.own;
        let tree = self.subtree;
        write!(
            f,
            "own/subtree: {}/{} requests, {}/{} prompt tokens, {}/{} output tokens, {}/{} µUSD known and {}/{} attempts at unknown cost",
            own.requests,
            tree.requests,
            own.prompt_tokens,
            tree.prompt_tokens,
            own.output_tokens,
            tree.output_tokens,
            own.known_cost_usd_micros,
            tree.known_cost_usd_micros,
            own.unknown_cost_attempts,
            tree.unknown_cost_attempts
        )
    }
}

impl SpawnUsage {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn include(&mut self, other: Self) {
        self.requests = self.requests.saturating_add(other.requests);
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.known_cost_usd_micros = self
            .known_cost_usd_micros
            .saturating_add(other.known_cost_usd_micros);
        self.unknown_cost_attempts = self
            .unknown_cost_attempts
            .saturating_add(other.unknown_cost_attempts);
        self.unsettled_attempts = self
            .unsettled_attempts
            .saturating_add(other.unsettled_attempts);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnLimitKind {
    Requests,
    Runtime,
    Cost,
    Context,
}

impl std::fmt::Display for SpawnLimitKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Requests => "requests",
            Self::Runtime => "runtime",
            Self::Cost => "cost",
            Self::Context => "context",
        };
        write!(f, "limit: {name}")
    }
}
