//! Per-server connect failure ledger (`~/.jcode/mcp-failures.json`).
//!
//! Every daemon, session and client process registers the configured MCP
//! servers on start. A server that cannot connect (missing binary, login
//! required) used to be retried, and logged, by each of them. The ledger is the
//! shared memory that stops that: it gives each failing server an exponential
//! backoff that holds across processes, one WARN per state change (failed,
//! recovered) instead of one per attempt, and the "needs login" status shown by
//! the MCP status surfaces.
//!
//! Readers use atomic snapshots. Serialize only the local read/modify/write,
//! never a connection attempt or login, so parallel servers keep their updates.

use super::protocol::{McpConfig, McpServerConfig, fingerprint_config};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const FILE: &str = "mcp-failures.json";
const BASE_BACKOFF: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureRecord {
    pub failures: u32,
    pub last_failed_unix: u64,
    pub message: String,
    /// The server needs `jcode mcp login`; retrying cannot succeed until then.
    pub needs_login: bool,
}

impl FailureRecord {
    /// Time left before this server may be tried again.
    pub fn retry_in(&self) -> Duration {
        let ready = self
            .last_failed_unix
            .saturating_add(backoff_for(self.failures).as_secs());
        Duration::from_secs(ready.saturating_sub(now_unix()))
    }
}

/// 30s, 60s, 120s ... capped at 30 minutes.
pub fn backoff_for(failures: u32) -> Duration {
    BASE_BACKOFF
        .saturating_mul(1 << failures.saturating_sub(1).min(10))
        .min(MAX_BACKOFF)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Errors that only an interactive login can fix.
fn is_login_error(message: &str) -> bool {
    message.contains("jcode mcp login")
        || message.contains("login may be required")
        || message.contains("rejected the configured Authorization header")
}

static MEMORY: Mutex<BTreeMap<String, FailureRecord>> = Mutex::new(BTreeMap::new());

fn path() -> Option<PathBuf> {
    crate::storage::jcode_dir().ok().map(|dir| dir.join(FILE))
}

fn load_file(path: &Path) -> BTreeMap<String, FailureRecord> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn load() -> BTreeMap<String, FailureRecord> {
    match path() {
        Some(path) => load_file(&path),
        None => MEMORY.lock().unwrap_or_else(|e| e.into_inner()).clone(),
    }
}

fn update<T>(edit: impl FnOnce(&mut BTreeMap<String, FailureRecord>) -> (T, bool)) -> T {
    let Some(path) = path() else {
        return edit(&mut MEMORY.lock().unwrap_or_else(|e| e.into_inner())).0;
    };
    let lock = super::writer_lock(&path);
    let mut records = load_file(&path);
    let (value, changed) = edit(&mut records);
    if changed {
        let written = lock
            .map_err(anyhow::Error::from)
            .and_then(|_lock| crate::storage::write_json_secret_cache(&path, &records));
        if let Err(error) = written {
            crate::logging::debug(&format!("MCP failure ledger not saved: {error}"));
        }
    }
    value
}

/// The server's recorded failure while its backoff has not elapsed.
pub fn backoff(name: &str) -> Option<FailureRecord> {
    load()
        .remove(name)
        .filter(|record| !record.retry_in().is_zero())
}

// A name is local to a project's configuration. Two projects using the
// same name for different commands must not reset each other's backoff.
fn connection_key(name: &str, config: &McpServerConfig) -> String {
    format!("{name}\0{}", fingerprint_config(config))
}

pub(super) fn connection_backoff(name: &str, config: &McpServerConfig) -> Option<FailureRecord> {
    backoff(&connection_key(name, config))
}

/// File locking can wait for a different daemon. Never do this on the
/// executor or while holding the connection and client maps.
pub(super) async fn finish_connection(name: &str, config: &McpServerConfig, error: Option<&str>) {
    let key = connection_key(name, config);
    let name = name.to_owned();
    let error = error.map(str::to_owned);
    if let Err(err) = tokio::task::spawn_blocking(move || match error {
        Some(message) => {
            record(&name, &key, &message);
        }
        None => recover(&name, &key),
    })
    .await
    {
        crate::logging::debug(&format!("MCP failure ledger update failed: {err}"));
    }
}

/// Record a failed attempt; WARN only when the server newly fails or changes
/// between "needs login" and "broken".
pub fn record_failure(name: &str, message: &str) -> FailureRecord {
    record(name, name, message)
}

fn record(name: &str, key: &str, message: &str) -> FailureRecord {
    let (record, changed) = update(|records| {
        let previous = records.get(key);
        let record = FailureRecord {
            failures: previous.map_or(0, |p| p.failures).saturating_add(1),
            last_failed_unix: now_unix(),
            message: message.to_string(),
            needs_login: is_login_error(message),
        };
        let changed = previous.is_none_or(|p| p.needs_login != record.needs_login);
        records.insert(key.to_owned(), record.clone());
        ((record, changed), true)
    });
    let line = format!(
        "MCP server '{name}' failed: {message}; retrying with backoff (next in {}s)",
        backoff_for(record.failures).as_secs()
    );
    if changed {
        crate::logging::warn(&line);
    } else {
        crate::logging::debug(&line);
    }
    record
}

/// Record a connection; WARN once if the server had been failing.
pub fn record_success(name: &str) {
    recover(name, name);
}

fn recover(name: &str, key: &str) {
    if remove(key) {
        crate::logging::warn(&format!("MCP server '{name}' recovered"));
    }
}

/// Forget a server's failures without a log line (explicit connect, login).
pub fn clear(name: &str) {
    update(|records| {
        let len = records.len();
        records.retain(|key, _| key.split('\0').next() != Some(name));
        ((), records.len() != len)
    });
}

fn remove(name: &str) -> bool {
    update(|records| {
        let removed = records.remove(name).is_some();
        (removed, removed)
    })
}

pub fn failure(name: &str) -> Option<FailureRecord> {
    load().remove(name)
}

/// The text shown wherever MCP status is listed.
pub fn status_line(name: &str) -> Option<String> {
    Some(format_status(name, failure(name)?))
}

pub fn connection_status(name: &str, config: &McpServerConfig) -> Option<String> {
    Some(format_status(name, failure(&connection_key(name, config))?))
}

fn format_status(name: &str, record: FailureRecord) -> String {
    if record.needs_login {
        format!("needs login: run `jcode mcp login {name}`")
    } else {
        format!(
            "failed {}x, next retry in {}s: {}",
            record.failures,
            record.retry_in().as_secs(),
            record.message
        )
    }
}

/// A missing executable becomes one actionable message naming the file(s) that
/// declare the server; every other error is kept as is.
pub fn describe_failure(
    name: &str,
    command: &str,
    project_dir: Option<&Path>,
    error: &anyhow::Error,
) -> String {
    let missing = error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    }) && error.to_string().starts_with("Failed to spawn MCP server");
    if !missing {
        return format!("{error:#}");
    }
    let files: Vec<String> = McpConfig::declaring_files(name, project_dir)
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    format!(
        "command `{command}` not found (declared in {}); install it or remove the entry",
        if files.is_empty() {
            "an unknown config".to_string()
        } else {
            files.join(", ")
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(backoff_for(1), Duration::from_secs(30));
        assert_eq!(backoff_for(2), Duration::from_secs(60));
        assert_eq!(backoff_for(3), Duration::from_secs(120));
        assert_eq!(backoff_for(40), MAX_BACKOFF);
    }

    #[test]
    fn failure_backs_off_then_recovery_clears_it() {
        let _guard = crate::storage::lock_test_env();
        let home = tempfile::tempdir().expect("tempdir");
        let _home = jcode_env::EnvVarGuard::set("JCODE_HOME", home.path());
        let name = "ledger-backoff-test";
        assert!(backoff(name).is_none());
        let first = record_failure(name, "boom");
        assert_eq!(first.failures, 1);
        assert!(!first.needs_login);
        assert!(
            backoff(name).is_some(),
            "a fresh failure must suppress retries"
        );
        assert_eq!(record_failure(name, "boom").failures, 2);
        record_success(name);
        assert!(backoff(name).is_none());
        assert!(status_line(name).is_none());
    }

    #[test]
    fn parallel_connection_results_preserve_each_servers_retry_window() {
        let _guard = crate::storage::lock_test_env();
        let home = tempfile::tempdir().unwrap();
        let _home = jcode_env::EnvVarGuard::set("JCODE_HOME", home.path());
        record_failure("restored", "offline");
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for i in 0..8 {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    record_failure("shared", "offline");
                    record_failure(&format!("server-{i}"), "offline");
                    if i == 0 {
                        record_success("restored");
                    }
                });
            }
        });
        let records = load();
        assert!(!records.contains_key("restored"));
        assert_eq!(records["shared"].failures, 8);
        for i in 0..8 {
            assert_eq!(records[&format!("server-{i}")].failures, 1);
        }
    }

    #[test]
    fn reconfiguring_a_server_restarts_its_retry_window() {
        let _guard = crate::storage::lock_test_env();
        let home = tempfile::tempdir().unwrap();
        let _home = jcode_env::EnvVarGuard::set("JCODE_HOME", home.path());
        let mut config: McpServerConfig =
            serde_json::from_value(serde_json::json!({"command":"first"})).unwrap();
        let first = config.clone();
        let first_key = connection_key("local", &first);
        record("local", &first_key, "offline");
        assert!(connection_backoff("local", &first).is_some());
        config.command = "second".into();
        assert!(connection_backoff("local", &config).is_none());
        let second_key = connection_key("local", &config);
        assert_eq!(record("local", &second_key, "offline").failures, 1);
        assert_eq!(record("local", &first_key, "offline").failures, 2);
        recover("local", &second_key);
        assert!(connection_status("local", &config).is_none());
        assert!(connection_status("local", &first).is_some());
        clear("local");
        assert!(connection_backoff("local", &first).is_none());
    }

    #[test]
    fn login_errors_are_reported_as_needing_login() {
        let _guard = crate::storage::lock_test_env();
        let home = tempfile::tempdir().expect("tempdir");
        let _home = jcode_env::EnvVarGuard::set("JCODE_HOME", home.path());
        let name = "ledger-login-test";
        record_failure(
            name,
            "MCP server 'x' requires authorization. Run `jcode mcp login x` in a terminal",
        );
        assert_eq!(
            status_line(name).as_deref(),
            Some("needs login: run `jcode mcp login ledger-login-test`")
        );
        clear(name);
        assert!(failure(name).is_none());
    }

    #[test]
    fn backoff_is_shared_through_the_home_file_with_private_permissions() {
        let _guard = crate::storage::lock_test_env();
        let home = tempfile::tempdir().expect("tempdir");
        let _home = jcode_env::EnvVarGuard::set("JCODE_HOME", home.path());
        record_failure("shared-file-test", "boom");
        // A different process sees the same state: nothing but the file is shared.
        let file = home.path().join(FILE);
        assert!(backoff("shared-file-test").is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file)
                .expect("ledger file")
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0);
        }
    }

    #[test]
    fn missing_binary_names_the_config_that_declares_it() {
        let _guard = crate::storage::lock_test_env();
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join(".mcp.json");
        std::fs::write(
            &file,
            r#"{"mcpServers":{"ghost-server":{"command":"/no/such/bin"}}}"#,
        )
        .expect("write config");
        let spawn_error = std::io::Error::from(std::io::ErrorKind::NotFound);
        let error =
            anyhow::Error::new(spawn_error).context("Failed to spawn MCP server: /no/such/bin");
        let message = describe_failure("ghost-server", "/no/such/bin", Some(dir.path()), &error);
        assert!(message.contains("`/no/such/bin` not found"), "{message}");
        assert!(message.contains(&file.display().to_string()), "{message}");
    }
}
