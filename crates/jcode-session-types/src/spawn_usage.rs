use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpawnUsage {
    pub requests: u64,
    pub prompt_tokens: u64,
    pub output_tokens: u64,
    pub known_cost_usd_micros: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_equivalent_usd_micros: Option<u64>,
    #[serde(skip_serializing_if = "is_zero")]
    pub unpriced_attempts: u64,
    pub unknown_cost_attempts: u64,
    /// Requests reserved before dispatch whose usage is not booked yet. One left
    /// over when the next round starts was interrupted, possibly after billing.
    pub unsettled_attempts: u64,
    pub stopped_by: Option<SpawnLimitKind>,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpawnAttemptCost {
    Metered(u64),
    ApiEquivalent(u64),
    Unpriced,
    MissingUsage,
    NotSent,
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
            "own/subtree: {}/{} requests, {}/{} prompt tokens, {}/{} output tokens",
            own.requests,
            tree.requests,
            own.prompt_tokens,
            tree.prompt_tokens,
            own.output_tokens,
            tree.output_tokens
        )?;
        if tree.known_cost_usd_micros != 0 {
            write!(
                f,
                ", {}/{} µUSD at metered rates",
                own.known_cost_usd_micros, tree.known_cost_usd_micros
            )?;
        }
        if let Some(estimated) = tree.api_equivalent_usd_micros {
            write!(
                f,
                ", {}/{} µUSD API-equivalent estimate (not billed)",
                own.api_equivalent_usd_micros.unwrap_or(0),
                estimated
            )?;
        }
        if tree.unpriced_attempts != 0 {
            write!(
                f,
                ", {}/{} attempts without a tariff",
                own.unpriced_attempts, tree.unpriced_attempts
            )?;
        }
        if tree.unknown_cost_attempts != 0 {
            write!(
                f,
                ", {}/{} attempts at unknown cost",
                own.unknown_cost_attempts, tree.unknown_cost_attempts
            )?;
        }
        Ok(())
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
        if let Some(estimated) = other.api_equivalent_usd_micros {
            self.api_equivalent_usd_micros = Some(
                self.api_equivalent_usd_micros
                    .unwrap_or(0)
                    .saturating_add(estimated),
            );
        }
        self.unpriced_attempts = self
            .unpriced_attempts
            .saturating_add(other.unpriced_attempts);
        self.unknown_cost_attempts = self
            .unknown_cost_attempts
            .saturating_add(other.unknown_cost_attempts);
        self.unsettled_attempts = self
            .unsettled_attempts
            .saturating_add(other.unsettled_attempts);
    }

    pub fn cost_for_budget(self) -> u64 {
        self.known_cost_usd_micros
            .saturating_add(self.api_equivalent_usd_micros.unwrap_or(0))
    }

    pub fn has_unaccounted_cost(self) -> bool {
        self.unknown_cost_attempts != 0 || self.unpriced_attempts != 0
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
