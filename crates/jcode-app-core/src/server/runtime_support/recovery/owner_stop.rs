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

/// A missing socket after shutdown still has the same canonical parent path.
fn socket_key(socket: &Path) -> u64 {
    let absolute = std::path::absolute(socket).unwrap_or_else(|_| socket.to_owned());
    let socket = match absolute
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .zip(absolute.file_name())
    {
        Some((parent, name)) => parent.join(name),
        None => absolute,
    };
    socket
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

fn path(socket: &Path) -> Result<PathBuf> {
    Ok(crate::storage::jcode_dir()?.join(format!("owner-stop-{:016x}.json", socket_key(socket))))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisedTurn {
    Serve,
    WaitForDaemon,
    WaitForClient,
}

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

const SHUTDOWN_PREFIX: &str = "shutdown-";

pub(in crate::server) fn shutdown_id(socket: &Path, pid: u32) -> String {
    format!(
        "{SHUTDOWN_PREFIX}{:016x}-{pid}-{}",
        socket_key(socket),
        uuid::Uuid::new_v4()
    )
}

fn shutdown_source(record: &ReloadRecoveryRecord) -> Option<(u64, u32)> {
    let (key, rest) = record
        .reload_id
        .strip_prefix(SHUTDOWN_PREFIX)?
        .split_once('-')?;
    let (pid, suffix) = rest.split_once('-')?;
    uuid::Uuid::parse_str(suffix).ok()?;
    Some((u64::from_str_radix(key, 16).ok()?, pid.parse().ok()?))
}

fn resumable_worker(record: &ReloadRecoveryRecord, socket_key: u64) -> bool {
    record.role == super::ReloadRecoveryRole::Headless
        && !record.wake
        && shutdown_source(record)
            .is_some_and(|(key, pid)| key == socket_key && pid != std::process::id())
}

/// The background sweep cannot admit legacy unscoped shutdown records, records
/// of another listener, or records just written by this daemon as it exits.
pub(in crate::server) fn allows_admission(record: &ReloadRecoveryRecord, socket: &Path) -> bool {
    !record.reload_id.starts_with(SHUTDOWN_PREFIX) || resumable_worker(record, socket_key(socket))
}

/// Do not resume pending turns after a start that is not an exec reload. With
/// `keep_shutdown_intents`, the intents a killed daemon recorded stay pending
/// for admission. Returns how many intents were cancelled.
pub(in crate::server) fn cancel_pending(
    socket: &Path,
    reason: &str,
    keep_shutdown_intents: bool,
) -> Result<usize> {
    let dir = recovery_dir()?;
    if !dir.exists() {
        return Ok(0);
    }
    let _guard = lock_store()?;
    let key = socket_key(socket);
    let mut cancelled = 0;
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().and_then(|extension| extension.to_str()) == Some("json")
            && let Some(mut record) = read_record_at(&path)?
            && record.status.needs_admission()
            && shutdown_source(&record).is_none_or(|(source_key, _)| source_key == key)
            && !(keep_shutdown_intents && resumable_worker(&record, key))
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
        match jcode_sys::kill(target, libc::SIGTERM) {
            Ok(()) => return Ok(()),
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
            Err(error) => return Err(error),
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

fn read(path: &Path) -> Result<Option<OwnerStop>> {
    if !path.try_exists()? {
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
