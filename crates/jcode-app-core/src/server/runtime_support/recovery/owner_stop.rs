//! The owner's durable intent to stop the daemon.
//!
//! A daemon that dies cannot tell who ended it. `jcode server stop` and a
//! `serve --replace` takeover write this record before they signal the daemon.
//! The next start reads it: with the record the owner ended those turns on
//! purpose and nothing resumes. Without it the daemon was ended by something
//! else (a logout, an OS force-quit, a crash) and its recorded turns continue.
//! A supervisor reads it too, so an automatic restart never undoes a stop.
//! The record belongs to one socket: daemons on other sockets share the home
//! and neither honour nor consume it.

use super::{
    ReloadRecoveryRecord, ReloadRecoveryStatus, lock_store, read_record_at, recovery_dir,
    write_outcome,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerStop {
    /// The daemon the owner asked to stop. Zero when the record was unreadable.
    pub pid: u32,
    pub requested_at: String,
    pub reason: String,
}

/// One record per socket. FNV-1a keeps the name stable across Rust versions.
fn path(socket: &Path) -> Result<PathBuf> {
    let hash = socket
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
    Ok(crate::storage::jcode_dir()?.join(format!("owner-stop-{hash:016x}.json")))
}

/// What a supervised daemon start does, decided from the socket and the owner's
/// recorded intent alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisedTurn {
    /// The socket is free and the owner did not stop the daemon: be the daemon.
    Serve,
    /// Another daemon owns the socket. Leave it alone and watch for its exit.
    WaitForDaemon,
    /// The owner stopped the daemon. Stay down until a client starts one.
    WaitForClient,
}

/// A record that cannot be read counts as a stop: restarting a daemon the owner
/// stopped is the worse mistake, and any client start recovers from a hold.
pub fn supervised_turn(
    listener_live: bool,
    owner_stop: &Result<Option<OwnerStop>>,
) -> SupervisedTurn {
    if listener_live {
        SupervisedTurn::WaitForDaemon
    } else if !matches!(owner_stop, Ok(None)) {
        SupervisedTurn::WaitForClient
    } else {
        SupervisedTurn::Serve
    }
}

/// Prefix of the reload id a terminated daemon stamps on the intents it records
/// for its running turns. See `persist_shutdown_recovery_intents`.
pub(in crate::server) const SHUTDOWN_RELOAD_ID_PREFIX: &str = "shutdown-";

fn is_shutdown_intent(record: &ReloadRecoveryRecord) -> bool {
    record.reload_id.starts_with(SHUTDOWN_RELOAD_ID_PREFIX)
}

/// Do not resume pending turns after a start that is not an exec reload. With
/// `keep_shutdown_intents`, the intents a killed daemon recorded stay pending
/// for admission. Returns how many intents were cancelled.
pub(in crate::server) fn cancel_pending(
    reason: &str,
    keep_shutdown_intents: bool,
) -> Result<usize> {
    let dir = recovery_dir()?;
    if !dir.exists() {
        return Ok(0);
    }
    let _guard = lock_store()?;
    let mut cancelled = 0;
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().and_then(|extension| extension.to_str()) == Some("json")
            && let Some(mut record) = read_record_at(&path)?
            && record.status.needs_admission()
            && !(keep_shutdown_intents && is_shutdown_intent(&record))
        {
            write_outcome(&mut record, ReloadRecoveryStatus::Cancelled, reason)?;
            cancelled += 1;
        }
    }
    Ok(cancelled)
}

/// Record the owner's intent, then end the daemon with SIGTERM. A failed signal
/// withdraws the record, so nothing is stopped on purpose that was not stopped.
#[cfg(unix)]
pub fn stop(socket: &Path, pid: u32, reason: &str, whole_group: bool) -> std::io::Result<()> {
    record(socket, pid, reason).map_err(std::io::Error::other)?;
    let signalled = signal_term(pid, whole_group);
    if signalled.is_err()
        && let Err(error) = clear(socket)
    {
        crate::logging::warn(&format!("Cannot withdraw the owner stop record: {error:#}"));
    }
    signalled
}

#[cfg(unix)]
fn signal_term(pid: u32, whole_group: bool) -> std::io::Result<()> {
    let pid = libc::pid_t::try_from(pid).map_err(std::io::Error::other)?;
    // A daemon run by a service manager may not lead a group of its own, so the
    // group signal falls back to the pid.
    let targets: &[libc::pid_t] = if whole_group { &[-pid, pid] } else { &[pid] };
    for &target in targets {
        // SAFETY: kill(2) takes plain integers and has no memory preconditions.
        if unsafe { libc::kill(target, libc::SIGTERM) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error);
        }
    }
    // Already gone.
    Ok(())
}

/// Persist the intent. Call before signalling, so a daemon that dies from the
/// signal always leaves the record for the next start.
pub fn record(socket: &Path, pid: u32, reason: &str) -> Result<()> {
    crate::storage::write_json(
        &path(socket)?,
        &OwnerStop {
            pid,
            requested_at: chrono::Utc::now().to_rfc3339(),
            reason: reason.to_string(),
        },
    )
}

/// The signal never went out, so nothing was stopped on purpose.
pub fn clear(socket: &Path) -> Result<()> {
    remove(&path(socket)?)
}

pub fn peek(socket: &Path) -> Result<Option<OwnerStop>> {
    read(&path(socket)?)
}

/// Read and retire the record. A start that honoured the stop consumes it, so
/// a later external kill is not mistaken for another owner stop.
pub(crate) fn take(socket: &Path) -> Result<Option<OwnerStop>> {
    let path = path(socket)?;
    let stop = read(&path)?;
    if stop.is_some() {
        remove(&path)?;
    }
    Ok(stop)
}

fn read(path: &Path) -> Result<Option<OwnerStop>> {
    if !path.exists() {
        return Ok(None);
    }
    match crate::storage::read_json(path) {
        Ok(stop) => Ok(Some(stop)),
        // An unparseable file still means the owner wrote it. Failing closed
        // keeps a damaged record from resuming turns the owner ended.
        Err(error) => {
            crate::logging::warn(&format!("Unreadable owner stop record: {error:#}"));
            Ok(Some(OwnerStop {
                pid: 0,
                requested_at: String::new(),
                reason: "unreadable owner stop record".into(),
            }))
        }
    }
}

fn remove(path: &Path) -> Result<()> {
    for candidate in [path.with_extension("bak"), path.to_path_buf()] {
        match std::fs::remove_file(&candidate) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stop() -> Result<Option<OwnerStop>> {
        Ok(Some(OwnerStop {
            pid: 1,
            requested_at: String::new(),
            reason: "jcode server stop".into(),
        }))
    }

    #[test]
    fn a_free_socket_with_no_owner_stop_is_served() {
        assert_eq!(supervised_turn(false, &Ok(None)), SupervisedTurn::Serve);
    }

    #[test]
    fn a_daemon_a_client_started_is_never_fought() {
        assert_eq!(
            supervised_turn(true, &Ok(None)),
            SupervisedTurn::WaitForDaemon
        );
        assert_eq!(
            supervised_turn(true, &stop()),
            SupervisedTurn::WaitForDaemon
        );
    }

    #[test]
    fn an_owner_stop_is_not_undone_by_a_restart() {
        assert_eq!(
            supervised_turn(false, &stop()),
            SupervisedTurn::WaitForClient
        );
        assert_eq!(
            supervised_turn(false, &Err(anyhow::anyhow!("unreadable"))),
            SupervisedTurn::WaitForClient
        );
    }
}

#[cfg(test)]
mod socket_scope_tests {
    use super::*;

    #[test]
    fn a_stop_belongs_to_the_socket_it_was_recorded_for() {
        let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let shared = Path::new("/run/user/1/jcode.sock");
        let custom = Path::new("/tmp/custom.sock");
        record(shared, 7, "jcode server stop").unwrap();
        assert_eq!(peek(custom).unwrap(), None);
        assert_eq!(take(custom).unwrap(), None);
        assert!(
            peek(shared).unwrap().is_some(),
            "another socket's start left it"
        );
        assert_eq!(take(shared).unwrap().map(|stop| stop.pid), Some(7));
        assert_eq!(peek(shared).unwrap(), None);
    }
}
