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
#[serde(from = "ServerConfigFile")]
pub struct ServerConfig {
    /// Ownership model for autonomous wake requests.
    pub wake_mode: WakeMode,
    /// Send mobile push notifications through the Jcode API when an account
    /// key is available. `None` means enabled; set `false` to opt out.
    pub mobile_push: Option<bool>,
    /// Days to keep finished background tasks and their output. Zero disables cleanup.
    pub background_task_retention_days: u64,
    /// Minutes between batched automatic reminders for a session. Zero disables.
    pub reminder_interval_minutes: u64,
    /// Repeat an unchanged pending await after this many minutes. Zero disables.
    pub reminder_backstop_minutes: u64,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfigFile::default().into()
    }
}

/// `[server]` as written on disk. `await_checkin_minutes` is the interval's
/// name before reminders were batched. A file may hold both names, and that
/// must not reject the whole config: the new name wins.
#[derive(Deserialize)]
#[serde(default)]
struct ServerConfigFile {
    wake_mode: WakeMode,
    mobile_push: Option<bool>,
    background_task_retention_days: u64,
    reminder_interval_minutes: Option<u64>,
    await_checkin_minutes: Option<u64>,
    reminder_backstop_minutes: u64,
}

impl Default for ServerConfigFile {
    fn default() -> Self {
        Self {
            wake_mode: WakeMode::default(),
            mobile_push: None,
            background_task_retention_days: 7,
            reminder_interval_minutes: None,
            await_checkin_minutes: None,
            reminder_backstop_minutes: 120,
        }
    }
}

impl From<ServerConfigFile> for ServerConfig {
    fn from(file: ServerConfigFile) -> Self {
        // Config is parsed on every load; say it once per process.
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if let (Some(new), Some(old)) = (file.reminder_interval_minutes, file.await_checkin_minutes)
            && !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            crate::logging::warn(&format!(
                "config [server]: both reminder_interval_minutes = {new} and legacy await_checkin_minutes = {old} are set; using reminder_interval_minutes"
            ));
        }
        Self {
            wake_mode: file.wake_mode,
            mobile_push: file.mobile_push,
            background_task_retention_days: file.background_task_retention_days,
            reminder_interval_minutes: file
                .reminder_interval_minutes
                .or(file.await_checkin_minutes)
                .unwrap_or(15),
            reminder_backstop_minutes: file.reminder_backstop_minutes,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::config::Config;

    fn interval(text: &str) -> u64 {
        toml::from_str::<Config>(text)
            .expect("the [server] section must parse")
            .server
            .reminder_interval_minutes
    }

    #[test]
    fn both_interval_keys_keep_the_config_and_prefer_the_new_key() {
        let config: Config = toml::from_str(
            "[server]\nawait_checkin_minutes = 1\nreminder_interval_minutes = 3\nbackground_task_retention_days = 2\n",
        )
        .expect("both interval keys must not reject the whole config");
        assert_eq!(config.server.reminder_interval_minutes, 3);
        assert_eq!(config.server.background_task_retention_days, 2);
    }

    #[test]
    fn either_interval_key_alone_sets_the_interval() {
        assert_eq!(interval("[server]\nawait_checkin_minutes = 4\n"), 4);
        assert_eq!(interval("[server]\nreminder_interval_minutes = 5\n"), 5);
        assert_eq!(interval(""), 15);
    }
}
