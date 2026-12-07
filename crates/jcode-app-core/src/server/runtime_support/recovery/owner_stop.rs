//! The owner's durable intent to stop the daemon.
//!
//! A daemon that dies cannot tell who ended it. `jcode server stop` and a
//! `serve --replace` takeover write this record before they signal the daemon.
//! The next start reads it: with the record the owner ended those turns on
//! purpose and nothing resumes. Without it the daemon was ended by something
//! else (a logout, an OS force-quit, a crash) and its recorded turns continue.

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

fn path() -> Result<PathBuf> {
    Ok(crate::storage::jcode_dir()?.join("owner-stop.json"))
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
pub fn stop(pid: u32, reason: &str, whole_group: bool) -> std::io::Result<()> {
    record(pid, reason).map_err(std::io::Error::other)?;
    let signalled = signal_term(pid, whole_group);
    if signalled.is_err()
        && let Err(error) = clear()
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
pub fn record(pid: u32, reason: &str) -> Result<()> {
    crate::storage::write_json(
        &path()?,
        &OwnerStop {
            pid,
            requested_at: chrono::Utc::now().to_rfc3339(),
            reason: reason.to_string(),
        },
    )
}

/// The signal never went out, so nothing was stopped on purpose.
pub fn clear() -> Result<()> {
    remove(&path()?)
}

pub fn peek() -> Result<Option<OwnerStop>> {
    read(&path()?)
}

/// Read and retire the record. A start that honoured the stop consumes it, so
/// a later external kill is not mistaken for another owner stop.
pub(crate) fn take() -> Result<Option<OwnerStop>> {
    let path = path()?;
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
