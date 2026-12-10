//! `[skill_suggestions]` section of the config: the background judge that
//! proposes a skill and infers pinned-mode states.

use serde::{Deserialize, Serialize};

/// Skill suggestion judge configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SkillSuggestionsConfig {
    /// Run the judge for sessions a user drives. Swarm workers and headless
    /// sessions never run it. Default: true.
    pub enabled: bool,
    /// Run the judge after every N completed turns. An active todo phase
    /// change adds one extra run. Default: 3. Zero disables the turn cadence.
    pub every_turns: u32,
    /// Minimum judge confidence (0.0 to 1.0) for a suggestion to be shown.
    /// Default: 0.6.
    pub min_confidence: f64,
    /// Optional sidecar model override. Defaults to the memory sidecar model.
    pub model: Option<String>,
}

impl Default for SkillSuggestionsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            every_turns: 3,
            min_confidence: 0.6,
            model: None,
        }
    }
}
