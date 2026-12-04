use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutAdmissionHold {
    pub rollout_id: String,
    pub phase: RolloutHoldPhase,
    pub blockers: Vec<RolloutBlocker>,
    pub deadline_unix_ms: u64,
    pub cancellable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RolloutHoldPhase {
    Checkpointing,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutBlocker {
    pub session_id: String,
    pub turn_age_secs: Option<u64>,
}

impl RolloutAdmissionHold {
    pub fn message(&self) -> String {
        match self.blockers.first() {
            Some(blocker) => {
                let age = blocker.turn_age_secs.map_or_else(String::new, |secs| {
                    format!(" ({}m {:02}s into its turn)", secs / 60, secs % 60)
                });
                format!(
                    "Held by rollout: saving the checkpoint for {}{age}. Sends resume automatically.",
                    blocker.session_id
                )
            }
            None => "Held by rollout: switching runtime. Sends resume automatically.".into(),
        }
    }
}
