//! Account routing policy: which credential serves each request, under which
//! limits, through which egress proxy.
//!
//! [`config`] holds the raw `config.toml` shapes, [`Policy::from_config`] turns
//! them into validated types, and [`decide`] is a pure function of the policy,
//! the measured [`Snapshot`], the human [`Intents`] and the [`Request`].

pub mod config;
mod economics;
mod engine;
mod policy;
pub mod state;
mod strategy;

pub use economics::{
    Balance, CacheContext, CacheFactors, Grant, Redemption, SWEEP_BEFORE_EXPIRY_SECS, Seam,
};
pub use engine::{
    AccountState, Availability, Capacity, DeadlineKind, Decision, GateLimitReading, GateOption,
    GateSwitch, Intents, PaidIntent, Reading, Request, Role, ScaleSource, Snapshot, Timed,
    account_capacity, admit_exact_pin, decide, gate_switch, sweep,
};
pub use policy::{
    Account, AccountId, Budget, Egress, ModelGlob, Policy, PolicyError, Priority, Scope, UNRANKED,
    Window,
};
pub use strategy::HealthTracker;

#[cfg(test)]
mod balance_tests;
#[cfg(test)]
mod economics_tests;
#[cfg(test)]
mod engine_tests;
#[cfg(test)]
mod policy_tests;
#[cfg(test)]
mod state_tests;
