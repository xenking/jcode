use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WakeMode {
    /// The daemon starts idle turns and interrupts running turns itself.
    #[default]
    Internal,
    /// The daemon emits a wake request and leaves turn scheduling to its operator.
    External,
}

impl WakeMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "internal" => Some(Self::Internal),
            "external" => Some(Self::External),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Ownership model for autonomous wake requests.
    pub wake_mode: WakeMode,
    /// Send mobile push notifications through the Jcode API when an account
    /// key is available. `None` means enabled; set `false` to opt out.
    pub mobile_push: Option<bool>,
    /// Days to keep finished background tasks and their output. Zero disables cleanup.
    pub background_task_retention_days: u64,
    /// Minutes between batched automatic reminders for a session. Zero disables.
    #[serde(alias = "await_checkin_minutes")]
    pub reminder_interval_minutes: u64,
    /// Repeat an unchanged pending await after this many minutes. Zero disables.
    pub reminder_backstop_minutes: u64,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            wake_mode: WakeMode::default(),
            mobile_push: None,
            background_task_retention_days: 7,
            reminder_interval_minutes: 15,
            reminder_backstop_minutes: 120,
        }
    }
}
