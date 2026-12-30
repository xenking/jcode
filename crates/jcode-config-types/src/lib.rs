//! Serde types for `config.toml`, split by section.
//!
//! Each section module owns its fields: environment overrides, persisted
//! preference setters and `/config` summaries live beside the type, so callers
//! ask for a change rather than assigning fields. This root only wires the
//! modules together and re-exports their public names.

#![deny(unsafe_code)]
use serde::{Deserialize, Serialize};

#[path = "sections/agents.rs"]
mod agents;
#[path = "sections/worker_policy.rs"]
mod worker_policy;
pub use worker_policy::{FailoverPolicy, WorkerModelChoices};
#[path = "sections/ambient.rs"]
mod ambient;
#[path = "sections/compaction.rs"]
mod compaction;
#[path = "sections/display.rs"]
mod display;
#[path = "sections/display_env.rs"]
mod display_env;
pub mod env;
#[path = "sections/features.rs"]
mod features;
#[path = "sections/gateway.rs"]
mod gateway;
#[path = "sections/iroh.rs"]
mod iroh;
#[path = "sections/keybinding_settings.rs"]
mod keybinding_settings;
pub mod keybindings;
#[path = "sections/launch_hotkeys.rs"]
mod launch_hotkeys;
#[path = "sections/menubar.rs"]
mod menubar;
#[path = "runtime/model_offers.rs"]
mod model_offers;
mod modes;
#[path = "runtime/named_providers.rs"]
mod named_providers;
#[path = "runtime/power.rs"]
mod power;
#[path = "runtime/provider.rs"]
mod provider;
mod serde_lenient;
#[path = "runtime/session.rs"]
mod session;
#[path = "sections/skill_suggestions.rs"]
mod skill_suggestions;
#[path = "runtime/terminal.rs"]
mod terminal;
#[path = "runtime/update_policy.rs"]
mod update_policy;
#[path = "runtime/web_search.rs"]
mod web_search;

pub use agents::{
    AdvisorConfig, AgentProfileConfig, AgentsConfig, AgentsSummary, ModelPromptConfig,
    ModelPromptMode, NestingConfig, NestingLevel, RemoteEmbedding, SwarmSpawnMode, WorkerModelSlot,
};
pub use ambient::{AmbientConfig, NotificationsConfig, SafetyConfig};
pub use compaction::{
    CompactionConfig, CompactionMode, CompactionOverride, CompactionSummary, NativeContextMode,
    NativeRanking,
};
pub use display::{DisplayConfig, ResumeOpenElsewhere, ResumeTimeMode, TodoHeaderMode};
pub use display_env::{AnimationPrefs, ColorEdit, ColorPrefs, DisplayPreference, RenderPrefs};
pub use features::{
    DEFAULT_UPDATE_BRANCH, DEFAULT_UPDATE_REPO, FeatureConfig, NativeScrollbarConfig,
};
pub use gateway::{DEFAULT_MAX_HARNESS_CONNECTIONS, GatewayConfig};
pub use iroh::{IrohConfig, IrohRelayUrl, IrohRelays};
pub use keybinding_settings::KeybindingsConfig;
pub use keybindings::{
    KEYBINDING_DEFAULTS, KeybindingDefault, KeybindingIssue, KeybindingIssueKind,
    KeybindingPlatform, KeybindingProvenance, PlatformDefault, default_binding,
    keybinding_defaults_report, validate_keybinding_defaults,
};
pub use launch_hotkeys::{LaunchHotkeyEntry, LaunchHotkeysConfig};
pub use menubar::MenubarConfig;
pub use model_offers::ModelsConfig;
pub use modes::{
    DiagramDisplayMode, DiagramPanePosition, DiffDisplayMode, LatexRenderingMode,
    MarkdownSpacingMode, ReasoningDisplayMode, SessionPickerResumeAction,
};
pub use named_providers::{
    ApiKeyModelCost, ApiKeyProfileConfig, LabelledApiKeyConfig, NamedProviderAuth,
    NamedProviderConfig, NamedProviderModelConfig, NamedProviderType,
};
pub use power::PowerConfig;
pub use provider::{AuthConfig, ProviderConfig};
pub use session::{HibernationMode, SessionConfig};
pub use skill_suggestions::SkillSuggestionsConfig;
pub use terminal::{AutoJudgeConfig, AutoReviewConfig, HookCommands, HooksConfig, TerminalConfig};
pub use update_policy::{AutoResetTrigger, CrossProviderFailoverMode, UpdateChannel};
pub use web_search::*;

fn default_true() -> bool {
    true
}

#[cfg(test)]
#[path = "tests/lib_snapcompact_config_tests.rs"]
mod lib_snapcompact_config_tests;

#[cfg(test)]
#[path = "tests/reasoning_display_defaults_tests.rs"]
mod reasoning_display_defaults_tests;

#[cfg(test)]
#[path = "tests/section_serde_tests.rs"]
mod section_serde_tests;
