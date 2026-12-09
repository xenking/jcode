use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::watch;

const TEMP_SERVER_ENV: &str = "JCODE_TEMP_SERVER";
const SERVER_SCOPE_ENV: &str = "JCODE_SERVER_SCOPE";
const OWNER_PID_ENV: &str = "JCODE_SERVER_OWNER_PID";
#[cfg(unix)]
use super::socket::OWNER_FD_ENV;
const TEMP_IDLE_SECS_ENV: &str = "JCODE_TEMP_SERVER_IDLE_SECS";
const DEFAULT_TEMP_IDLE_SECS: u64 = 30 * 60;
const TEMP_SERVER_EXIT_CODE: i32 = super::EXIT_IDLE_TIMEOUT;

/// Wait (bounded) for an in-flight session save before the process exits.
/// Exiting between a checkpoint's snapshot write and journal delete used to
/// duplicate history on the next load (#1632).
pub(crate) async fn drain_session_saves_before_exit() {
    let drained = tokio::task::spawn_blocking(|| {
        crate::session::drain_saves_for_shutdown(Duration::from_secs(5))
    })
    .await
    .unwrap_or(false);
    if !drained {
        crate::logging::warn("Shutdown: a session save was still running after 5s; exiting anyway");
    }
    flush_deferred_persistence().await;
}

pub(super) async fn flush_deferred_persistence() {
    let flush = tokio::task::spawn_blocking(crate::persistence_batch::finish_daemon);
    if tokio::time::timeout(Duration::from_secs(5), flush)
        .await
        .is_err()
    {
        crate::logging::warn(
            "Shutdown: deferred persistence did not flush after 5s; exiting anyway",
        );
    }
}

/// Persist queued deferred writes without ending write combining.
///
/// Reload preparation runs inside a future that a rollout cancel or hold
/// deadline can drop, and the daemon keeps serving afterwards. Only the
/// terminal [`flush_deferred_persistence`] may run once exec is committed.
pub(super) async fn drain_deferred_persistence() {
    let flush = tokio::task::spawn_blocking(crate::persistence_batch::flush_pending_daemon);
    if tokio::time::timeout(Duration::from_secs(5), flush)
        .await
        .is_err()
    {
        crate::logging::warn(
            "Reload: deferred persistence did not drain after 5s; continuing with it armed",
        );
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TemporaryServerPolicy {
    pub(crate) owner_pid: Option<u32>,
    pub(crate) idle_timeout_secs: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct TemporaryServerMetadata {
    schema_version: u32,
    scope: String,
    pid: u32,
    ppid: Option<u32>,
    owner_pid: Option<u32>,
    started_at: String,
    socket_path: String,
    debug_socket_path: String,
    idle_timeout_secs: u64,
    argv: Vec<String>,
}

pub fn configure_temporary_server(owner_pid: Option<u32>, idle_timeout_secs: Option<u64>) {
    crate::env::set_var(TEMP_SERVER_ENV, "1");
    crate::env::set_var(SERVER_SCOPE_ENV, "temporary");
    if let Some(owner_pid) = owner_pid {
        crate::env::set_var(OWNER_PID_ENV, owner_pid.to_string());
    }
    if let Some(idle_timeout_secs) = idle_timeout_secs {
        crate::env::set_var(TEMP_IDLE_SECS_ENV, idle_timeout_secs.to_string());
    }
}

pub fn configure_persistent_server() {
    crate::env::remove_var(TEMP_SERVER_ENV);
    crate::env::set_var(SERVER_SCOPE_ENV, "persistent");
}

pub(crate) fn persistent_server_enabled() -> bool {
    jcode_env::var(SERVER_SCOPE_ENV).as_deref() == Ok("persistent")
}

/// An implicit private daemon keeps the usual idle budget, even with debug
/// enabled. Preserve explicit policies inherited during a reload.
pub fn configure_private_server(owner_pid: Option<u32>, idle_timeout_secs: Option<u64>) {
    if !persistent_server_enabled() && !temporary_server_enabled() {
        let timeout = idle_timeout_secs.or_else(|| {
            jcode_env::var_os(TEMP_IDLE_SECS_ENV)
                .is_none()
                .then_some(super::IDLE_TIMEOUT_SECS)
        });
        configure_temporary_server(owner_pid, timeout);
    }
}

pub(crate) fn temporary_server_policy_from_env() -> Option<TemporaryServerPolicy> {
    if !temporary_server_enabled() {
        return None;
    }
    let owner_pid = jcode_env::var(OWNER_PID_ENV)
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|pid| *pid > 0);
    let idle_timeout_secs = jcode_env::var(TEMP_IDLE_SECS_ENV)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_TEMP_IDLE_SECS);

    Some(TemporaryServerPolicy {
        owner_pid,
        idle_timeout_secs,
    })
}

pub(crate) fn temporary_server_enabled() -> bool {
    env_truthy(TEMP_SERVER_ENV)
        || jcode_env::var(SERVER_SCOPE_ENV)
            .ok()
            .map(|value| value.eq_ignore_ascii_case("temporary"))
            .unwrap_or(false)
}

fn env_truthy(name: &str) -> bool {
    jcode_env::var(name)
        .ok()
        .map(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

pub(crate) fn metadata_path(socket_path: &Path) -> PathBuf {
    let filename = socket_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("jcode.sock");
    socket_path.with_file_name(format!("{filename}.server.json"))
}

pub(crate) fn write_temporary_metadata(
    socket_path: &Path,
    debug_socket_path: &Path,
    policy: &TemporaryServerPolicy,
) -> Option<PathBuf> {
    let path = metadata_path(socket_path);
    let metadata = TemporaryServerMetadata {
        schema_version: 1,
        scope: "temporary".to_string(),
        pid: std::process::id(),
        ppid: parent_pid(),
        owner_pid: policy.owner_pid,
        started_at: chrono::Utc::now().to_rfc3339(),
        socket_path: socket_path.display().to_string(),
        debug_socket_path: debug_socket_path.display().to_string(),
        idle_timeout_secs: policy.idle_timeout_secs,
        argv: std::env::args().collect(),
    };

    if let Some(parent) = path.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        crate::logging::warn(&format!(
            "Failed to create temporary server metadata directory {}: {}",
            parent.display(),
            error
        ));
        return None;
    }

    match serde_json::to_vec_pretty(&metadata)
        .ok()
        .and_then(|bytes| std::fs::write(&path, bytes).ok().map(|_| ()))
    {
        Some(()) => Some(path),
        None => {
            crate::logging::warn(&format!(
                "Failed to write temporary server metadata {}",
                path.display()
            ));
            None
        }
    }
}

pub(crate) fn cleanup_temporary_metadata(socket_path: &Path) {
    let _ = std::fs::remove_file(metadata_path(socket_path));
}

pub(crate) fn spawn_temporary_lifecycle_monitor(
    client_activity: watch::Receiver<bool>,
    sessions: super::SessionAgents,
    swarm_state: super::SwarmState,
    socket_path: PathBuf,
    debug_socket_path: PathBuf,
    server_name: String,
    policy: TemporaryServerPolicy,
) {
    tokio::spawn(async move {
        let idle_timeout = Duration::from_secs(policy.idle_timeout_secs);
        tokio::select! {
            () = wait_for_temporary_idle(client_activity, &sessions, &swarm_state, idle_timeout) => {
                crate::logging::info("Temporary server idle timeout reached. Shutting down.");
            }
            owner_pid = wait_for_owner_exit(policy.owner_pid) => {
                crate::logging::info(&format!(
                    "Temporary server owner pid {} is gone. Shutting down.",
                    owner_pid
                ));
            }
        }
        shutdown_temporary_server(&server_name, &socket_path, &debug_socket_path).await;
    });
}

async fn wait_for_temporary_idle(
    mut client_activity: watch::Receiver<bool>,
    sessions: &super::SessionAgents,
    swarm_state: &super::SwarmState,
    idle_timeout: Duration,
) {
    loop {
        if *client_activity.borrow_and_update() {
            if client_activity.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
            continue;
        }

        let workers_running = super::has_live_headless_worker(sessions, swarm_state).await;
        let delay = if workers_running {
            // Workers can outlive their client. They don't own a socket, so
            // only in this case recheck liveness until the last worker exits.
            Duration::from_secs(10)
        } else {
            idle_timeout
        };
        match tokio::time::timeout(delay, client_activity.changed()).await {
            Ok(Ok(())) => continue,
            Ok(Err(_)) => std::future::pending::<()>().await,
            Err(_)
                if !workers_running
                    && !super::has_live_headless_worker(sessions, swarm_state).await
                    && matches!(client_activity.has_changed(), Ok(false)) =>
            {
                return;
            }
            Err(_) => continue,
        }
    }
}

async fn wait_for_owner_exit(owner_pid: Option<u32>) -> u32 {
    let Some(pid) = owner_pid.filter(|&pid| pid != std::process::id()) else {
        return std::future::pending().await;
    };
    #[cfg(unix)]
    if let Some(mut socket) = take_owner_socket() {
        // The channel carries no data. Its peer is held open only by our
        // launcher, so EOF is reliable even when the owner PID gets reused.
        use tokio::io::AsyncReadExt;
        if matches!(socket.read(&mut [0u8; 1]).await, Ok(0)) {
            return pid;
        }
    }
    while process_alive(pid) {
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
    pid
}

#[cfg(unix)]
fn take_owner_socket() -> Option<tokio::net::UnixStream> {
    use std::os::fd::FromRawFd;

    let fd = jcode_env::var(OWNER_FD_ENV).ok()?.parse::<i32>().ok()?;
    crate::env::remove_var(OWNER_FD_ENV);
    // SAFETY: F_GETFD only queries descriptor flags and touches no memory.
    if fd < 3 || unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return None;
    }
    // This fd is deliberately inherited by spawn_server_notify_impl. Don't
    // pass it to tools. An exec-based reload falls back to owner_pid instead.
    // SAFETY: the inherited fd is open (checked above) and nothing else owns it.
    let socket = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
    if let Err(error) = super::socket::mark_close_on_exec(&socket) {
        crate::logging::warn(&format!("Cannot protect inherited owner socket: {error}"));
        return None;
    }
    socket.set_nonblocking(true).ok()?;
    tokio::net::UnixStream::from_std(socket).ok()
}

async fn shutdown_temporary_server(
    server_name: &str,
    socket_path: &Path,
    debug_socket_path: &Path,
) -> ! {
    let _admission = crate::turn_activity::global().close_admission();
    crate::transport::remove_socket(socket_path);
    crate::transport::remove_socket(debug_socket_path);
    drain_session_saves_before_exit().await;
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        crate::registry::unregister_server(server_name),
    )
    .await;
    cleanup_temporary_metadata(socket_path);
    // `std::process::exit` skips `DaemonLockGuard::drop`, so clear the lock
    // this process holds. Per-run sockets would otherwise leave one stale lock
    // file behind per run.
    #[cfg(unix)]
    super::socket::cleanup_held_daemon_lock();
    // Same for the build-hash sidecar the registry publisher writes next to
    // the socket: an ephemeral server must leave nothing behind.
    let _ = std::fs::remove_file(format!("{}.hash", socket_path.display()));
    flush_deferred_persistence().await;
    std::process::exit(TEMP_SERVER_EXIT_CODE);
}

#[cfg(unix)]
fn parent_pid() -> Option<u32> {
    let ppid = jcode_sys::getppid();
    (ppid > 0).then_some(ppid as u32)
}

#[cfg(not(unix))]
fn parent_pid() -> Option<u32> {
    None
}

#[cfg(unix)]
pub(crate) fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }

    jcode_sys::pid_exists(pid as i32)
}

/// Owner liveness on non-Unix hosts.
///
/// This used to return `true` unconditionally, which was harmless only while
/// nothing depended on it. Now that a headless `run` owns a temporary server
/// through `--owner-pid`, an always-alive answer means the owner's exit is
/// never noticed on Windows and the server lingers until the idle timeout
/// (30 minutes by default, and the timer does not even start while workers are
/// alive). Delegate to the real check the registry already uses.
///
/// Note the asymmetry with the Unix arm above: that one treats `EPERM` as
/// alive, whereas `is_process_running` reports a process it cannot open as
/// gone. For an owner we spawned ourselves, under the same user, the query
/// right is available; and erring toward "gone" only retires a temporary
/// server early, which is the safe direction for one that is supposed to be
/// ephemeral.
#[cfg(not(unix))]
pub(crate) fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }

    crate::platform::is_process_running(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        entries: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvGuard {
        fn capture(names: &[&'static str]) -> Self {
            // Shared process-wide lock: env vars are global, so a private
            // mutex here would race every other env-mutating test (issue #593).
            let _lock = crate::storage::lock_test_env();
            let entries = names
                .iter()
                .map(|name| (*name, jcode_env::var_os(name)))
                .collect();
            Self { _lock, entries }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, value) in &self.entries {
                if let Some(value) = value {
                    crate::env::set_var(name, value);
                } else {
                    crate::env::remove_var(name);
                }
            }
        }
    }

    #[test]
    fn temporary_policy_requires_explicit_marker() {
        let _guard = EnvGuard::capture(&[TEMP_SERVER_ENV, SERVER_SCOPE_ENV, OWNER_PID_ENV]);
        crate::env::remove_var(TEMP_SERVER_ENV);
        crate::env::remove_var(SERVER_SCOPE_ENV);
        crate::env::set_var(OWNER_PID_ENV, "123");

        assert_eq!(temporary_server_policy_from_env(), None);
    }

    #[test]
    fn temporary_policy_reads_owner_and_timeout() {
        let _guard = EnvGuard::capture(&[
            TEMP_SERVER_ENV,
            SERVER_SCOPE_ENV,
            OWNER_PID_ENV,
            TEMP_IDLE_SECS_ENV,
        ]);
        crate::env::set_var(SERVER_SCOPE_ENV, "temporary");
        crate::env::set_var(OWNER_PID_ENV, "123");
        crate::env::set_var(TEMP_IDLE_SECS_ENV, "42");

        assert_eq!(
            temporary_server_policy_from_env(),
            Some(TemporaryServerPolicy {
                owner_pid: Some(123),
                idle_timeout_secs: 42,
            })
        );
    }

    #[test]
    fn temporary_metadata_path_is_socket_scoped() {
        assert_eq!(
            metadata_path(Path::new("/tmp/example/jcode.sock")),
            PathBuf::from("/tmp/example/jcode.sock.server.json")
        );
    }

    #[cfg(unix)]
    #[test]
    fn current_process_is_alive() {
        assert!(process_alive(std::process::id()));
        assert!(!process_alive(0));
    }

    /// The non-Unix `process_alive` arm delegates to `is_process_running`, and
    /// that arm only compiles in CI. Exercise the helper itself here so a wrong
    /// path or signature cannot reach Windows unnoticed.
    ///
    /// Pid 0 is deliberately not asserted against the helper: on Unix
    /// `kill(0, 0)` signals the caller's whole process group and reports
    /// "alive", which is why `process_alive` screens pid 0 out before calling
    /// it rather than trusting it.
    #[test]
    fn platform_process_running_detects_this_process() {
        assert!(crate::platform::is_process_running(std::process::id()));
    }
}
