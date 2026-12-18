//! Local enrollment of peers that may start workers on this daemon, and the
//! workspace a prepared attempt gets.
//!
//! The daemon role on the iroh listener only lets a peer exchange messages
//! and commits. Starting a worker runs tools as this daemon's user, so W
//! requires its own default-deny enrollment: a peer ID and the workspace
//! roots it may use. The file is read on every prepare, commit and lease
//! challenge, so `jcode iroh enroll` applies without a restart.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use jcode_federation_types::{DaemonId, SeatId, spawn::SpawnRefusalKind};
use serde::{Deserialize, Serialize};

use super::refusal::Refusal;

const FILE: &str = "spawn-enroll.json";

#[derive(Debug, Default, Serialize, Deserialize)]
struct Enrollments(BTreeMap<String, Vec<String>>);

pub(crate) fn enroll_path(home: &Path) -> PathBuf {
    home.join("iroh").join(FILE)
}

fn load(home: &Path) -> Result<Enrollments> {
    let path = enroll_path(home);
    match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Enrollments::default()),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

fn save(home: &Path, enrollments: &Enrollments) -> Result<()> {
    let path = enroll_path(home);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::storage::write_json_secret(&path, enrollments)
}

/// Enroll `peer` with its allowed workspace roots. An empty root list allows
/// only the fresh directory W creates under its own Jcode home.
pub fn enroll(home: &Path, peer: DaemonId, roots: &[PathBuf]) -> Result<()> {
    let mut canonical = Vec::new();
    for root in roots {
        let resolved = fs::canonicalize(root)
            .with_context(|| format!("workspace root {} is not accessible", root.display()))?;
        if !resolved.is_dir() {
            bail!("workspace root {} is not a directory", resolved.display());
        }
        canonical.push(resolved.display().to_string());
    }
    let mut enrollments = load(home)?;
    enrollments.0.insert(peer.to_string(), canonical);
    save(home, &enrollments)
}

/// Remove `peer`. Returns whether it was enrolled.
pub fn unenroll(home: &Path, peer: DaemonId) -> Result<bool> {
    let mut enrollments = load(home)?;
    let removed = enrollments.0.remove(&peer.to_string()).is_some();
    if removed {
        save(home, &enrollments)?;
    }
    Ok(removed)
}

pub(crate) fn roots(home: &Path, peer: DaemonId) -> Result<Option<Vec<PathBuf>>> {
    let enrollments = load(home)?;
    Ok(enrollments
        .0
        .get(&peer.to_string())
        .map(|roots| roots.iter().map(PathBuf::from).collect()))
}

pub(crate) fn require_enrolled(home: &Path, peer: DaemonId) -> Result<Vec<PathBuf>, Refusal> {
    match roots(home, peer) {
        Ok(Some(roots)) => Ok(roots),
        Ok(None) => Err(Refusal::new(
            SpawnRefusalKind::NotVisible,
            format!(
                "this daemon has not enrolled {peer} for remote spawn. The owner of this daemon allows it with: jcode iroh enroll {peer} --root <path>"
            ),
        )),
        Err(error) => {
            crate::logging::warn(&format!("federation spawn enrollment: {error:#}"));
            Err(Refusal::new(
                SpawnRefusalKind::Unavailable,
                "the spawn enrollment file is unreadable",
            ))
        }
    }
}

/// Resolve the workspace for a prepared attempt. A named path must exist, be
/// a directory, canonicalize inside one of the peer's enrolled roots, and be
/// readable. No path creates a fresh directory under this daemon's Jcode
/// home, always allowed for an enrolled peer.
pub(crate) fn workspace(
    home: &Path,
    peer: DaemonId,
    requested: Option<&str>,
    seat: SeatId,
    generation: u64,
) -> Result<PathBuf, Refusal> {
    let roots = require_enrolled(home, peer)?;
    let Some(requested) = requested.map(str::trim).filter(|path| !path.is_empty()) else {
        let dir = home
            .join("spawn")
            .join("workspaces")
            .join(format!("{}-{generation}", seat.0));
        fs::create_dir_all(&dir).map_err(|error| {
            Refusal::new(
                SpawnRefusalKind::WorkspaceUnavailable,
                format!("cannot create workspace {}: {error}", dir.display()),
            )
        })?;
        return Ok(dir);
    };
    let path = PathBuf::from(requested);
    let metadata = fs::metadata(&path).map_err(|error| {
        Refusal::new(
            SpawnRefusalKind::WorkspaceUnavailable,
            format!("cannot open workspace {requested}: {error}"),
        )
    })?;
    if !metadata.is_dir() {
        return Err(Refusal::new(
            SpawnRefusalKind::WorkspaceUnavailable,
            format!("cannot open workspace {requested}: not a directory"),
        ));
    }
    let resolved = fs::canonicalize(&path).map_err(|error| {
        Refusal::new(
            SpawnRefusalKind::WorkspaceUnavailable,
            format!("cannot open workspace {requested}: {error}"),
        )
    })?;
    let inside = roots.iter().any(|root| resolved.starts_with(root));
    if !inside {
        let allowed = if roots.is_empty() {
            "none".to_string()
        } else {
            roots
                .iter()
                .map(|root| root.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(Refusal::new(
            SpawnRefusalKind::WorkspaceUnavailable,
            format!("refuses workspace {requested}: outside its enrolled roots ({allowed})"),
        ));
    }
    fs::read_dir(&resolved).map_err(|error| {
        Refusal::new(
            SpawnRefusalKind::WorkspaceUnavailable,
            format!("cannot open workspace {requested}: {error}"),
        )
    })?;
    Ok(resolved)
}
