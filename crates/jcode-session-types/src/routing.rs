//! Account routing wire types: the gate the daemon raises when a limit is
//! reached, the answers a client sends back, and the intents a human sets.
//!
//! Everything is additive. A client that does not know the routing events
//! ignores them and a daemon without routing never sends them.

use serde::{Deserialize, Serialize};

/// The account and model held at the gate. Meter details are absent when no
/// measured limit is attributable to the account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingGateLimit {
    pub account: String,
    pub model: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold_percent: Option<f64>,
}

/// The daemon accepted Wait for this gate. Times are Unix seconds. The next
/// policy check may be earlier or later than the provider's stated reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingGateWait {
    pub resets_at: i64,
    pub recheck_at: i64,
}

/// The offered model route. Its credential is the option's `account`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingGateTarget {
    pub model: String,
    pub provider: String,
    pub paid: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_choices: Vec<RoutingGateModelChoice>,
}

/// A catalog route selectable by its position in this gate's immutable offer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingGateModelChoice {
    pub route_id: usize,
    pub model: String,
    pub provider: String,
    pub api_method: String,
    pub paid: bool,
}

/// One way out of a routing gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RoutingGateOption {
    /// Move to the offered route on `account`. `detail` can name a different
    /// model/provider and must be shown before the user chooses.
    Switch {
        account: String,
        detail: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<RoutingGateTarget>,
    },
    /// Compact on the current account while its cache is warm, then move to
    /// `account` with the smaller context.
    CompactSwitch {
        account: String,
        detail: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<RoutingGateTarget>,
    },
    /// Redeem a reset grant on `account` (the current one) and stay there.
    /// `expires_at` is when the grant lapses (unix seconds).
    RedeemReset { account: String, expires_at: i64 },
    /// Wait for the limit window to reset (unix seconds).
    WaitUntil { resets_at: i64 },
    /// Keep spending on `account` past its limit for a while.
    Ack { account: String },
}

/// A client's answer to a [`RoutingGateOption`] list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RoutingGateChoice {
    /// Move this session to `account` and run the turn there.
    Switch { account: String },
    /// Run the waiting turn on this exact route from the gate's offer.
    SwitchModel { route_id: usize },
    /// Compact on the current account, then move to `account`.
    CompactSwitch { account: String },
    /// Redeem the offered reset grant and run the turn where it is.
    RedeemReset,
    /// Hold the turn until the reset offered by `WaitUntil`.
    Wait,
    /// Keep spending on the current account for `minutes`.
    Ack { minutes: u32 },
    /// Drop the turn.
    Cancel,
}

/// A human routing intent sent from a session.
///
/// Session-scoped actions (`Pin`, `Switch`, `Unstick`) apply to the requesting
/// session. `account: None` clears the pin or switch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum RoutingIntentAction {
    Status,
    Pin {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
    PinRoute {
        model: String,
        provider: String,
        api_method: String,
        account: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_secs: Option<u64>,
    },
    UnpinRoute,
    RoutePinStatus,
    PinRouteForServer {
        model: String,
        provider: String,
        api_method: String,
        account: String,
        duration_secs: u64,
    },
    UnpinRouteForServer,
    RoutePinStatusForServer,
    Switch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
    /// Hold every interactive session on `account`. `account: None` clears it.
    Hold {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        minutes: Option<u32>,
    },
    Ack {
        account: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        minutes: Option<u32>,
    },
    /// `auto`, `off`, or a duration such as `2h`.
    Paid {
        mode: String,
    },
    Unstick,
}

impl RoutingIntentAction {
    pub fn is_route_pin(&self) -> bool {
        matches!(
            self,
            Self::PinRoute { .. }
                | Self::UnpinRoute
                | Self::RoutePinStatus
                | Self::PinRouteForServer { .. }
                | Self::UnpinRouteForServer
                | Self::RoutePinStatusForServer
        )
    }

    pub fn changes_server_route_pin(&self) -> bool {
        matches!(
            self,
            Self::PinRouteForServer { .. } | Self::UnpinRouteForServer
        )
    }
}

/// Capability string both the daemon and the harness bridge advertise when they
/// carry the routing events, gate answers, intents and the routing view.
pub const ROUTING_CAPABILITY: &str = "routing_v1";

pub const ROUTE_PIN_CAPABILITY: &str = "route_pin_v1";
/// Session pins honor effort and speed for the same selected model and credential.
pub const ROUTE_PIN_SETTINGS_CAPABILITY: &str = "route_pin_settings_v1";
pub const ROUTE_PIN_STOPPED_PREFIX: &str = "Pinned route stopped the turn: ";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingRoutePinScope {
    Session,
    Server,
}

/// Exact credential and model for a session or server. Contains no secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingRoutePin {
    pub model: String,
    pub provider: String,
    pub api_method: String,
    pub account: String,
    pub scope: RoutingRoutePinScope,
    /// Unix seconds. `None` lasts until the session explicitly unpins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

/// The routing configuration and what it measures right now, for a settings
/// page. Everything here is metadata: no key or token ever appears.
///
/// Unreadable meters are `None` and render as unknown, never as zero.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RoutingView {
    /// `off`, `shadow` or `auto`.
    pub mode: String,
    /// `auto` or `off`: whether automatic routing may use paid accounts.
    pub paid: String,
    /// Configuration problems, one per line. The rest of the view still loads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<RoutingAccountView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub budgets: Vec<RoutingBudgetView>,
    /// Labelled API keys per provider, with or without a routing account.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub api_keys: Vec<RoutingApiKeyView>,
}

/// One `[[routing.accounts]]` entry with the windows its provider reports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingAccountView {
    /// `provider` or `provider:label`.
    pub id: String,
    /// Resolved icon: the configured `icon`, else the stable default for the
    /// label when the provider has several accounts, else none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// `subscription`, `credits` or `metered`.
    pub kind: String,
    /// Flat priority, or the `default` entry of a per-class map. Lower wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<u32>,
    /// Per model class priority.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub class_priority: std::collections::BTreeMap<String, u32>,
    /// Model globs the account serves. Empty serves every model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress: Option<String>,
    /// `switch`, `ask` or `block`.
    pub on_limit: String,
    /// Usage windows measured now. Empty means unknown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<RoutingWindowView>,
    /// Capacity of the account's subscription percent windows, when a valid
    /// routing policy exists. Units are API-equivalent USD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<RoutingCapacityView>,
}

/// One account's capacity in absolute units (one unit is one API-equivalent
/// USD). Unknown meters are absent, never zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingCapacityView {
    /// Configured or plan capacity multiplier (`20` for Max 20x, else 1).
    pub multiplier: f64,
    /// Own measured USD per percent, when history exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_scale: Option<f64>,
    /// Effective USD per percent used for room and throughput.
    pub effective_scale: f64,
    /// `measured`, `derived from <accounts>` or `plan default`.
    pub scale_source: String,
    /// Room in the holding (longest) window, in units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_units: Option<f64>,
    /// When the room stops being worth anything (unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<i64>,
    /// `reset` for a window reset or `grant` for an expiring reset grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_kind: Option<String>,
    /// What expected demand and shorter windows let the account absorb before
    /// the deadline, in units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub absorb_units: Option<f64>,
    /// Holding room is at least absorb, so spending it first beats priority.
    #[serde(default)]
    pub use_or_lose: bool,
}

/// One usage window of an account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingWindowView {
    /// `5h`, `1w`, `month`, ... (a week is `1w`, never `7d`).
    pub window: String,
    /// `percent`, `usd`, `credits` or `tokens`.
    pub unit: String,
    pub used: f64,
    /// The provider's own cap for non-percent units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    /// Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
    /// A window that only counts for one model class.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_class: Option<String>,
}

/// One `[[routing.budgets]]` entry with its live usage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingBudgetView {
    pub name: String,
    /// `account`, `provider` or `model`.
    pub scope_kind: String,
    pub scope: String,
    /// `provider` (live meter) or `ledger` (locally priced usage).
    pub meter: String,
    pub window: String,
    /// `percent`, `usd`, `credits` or `tokens`.
    pub unit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warn: Option<f64>,
    pub limit: f64,
    /// `audit`, `switch`, `ask` or `block`.
    pub action: String,
    /// Usage in `unit` within the window. `None` when the meter is unreadable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
}

/// The credentials of one API-key provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingApiKeyView {
    pub provider: String,
    pub keys: Vec<RoutingKeyView>,
}

/// One API key, by label. Never carries the key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutingKeyView {
    /// `provider` for the unlabelled key, `provider:label` otherwise.
    pub account: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// `default`, `stored` or `key_command`.
    pub source: String,
    /// Requests use this key right now.
    pub active: bool,
    /// Whether a routing account is configured for it.
    pub routed: bool,
    /// Usage windows measured now. Empty means unknown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<RoutingWindowView>,
}
