use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::Result;
use jcode_federation_types::OpId;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Fence {
    Governance { operation: OpId },
    Local(String),
}

fn root() -> Result<PathBuf> {
    Ok(crate::storage::jcode_dir()?.join("stopped-sessions"))
}

pub(super) fn stop_path(session_id: &str) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};
    let key = Sha256::digest(session_id.as_bytes());
    Ok(root()?.join(format!("{key:x}.json")))
}

fn witness(operation: OpId) -> Result<PathBuf> {
    Ok(root()?
        .join("committed-governance")
        .join(format!("{operation}.json")))
}

pub(crate) fn governance_stop_committed(operation: OpId) -> Result<bool> {
    Ok(witness(operation)?.try_exists()?)
}

pub(crate) fn session_is_stopped(session_id: &str) -> bool {
    stop_state(session_id).unwrap_or(true)
}

pub(crate) fn stop_state(session_id: &str) -> Result<bool> {
    Ok(stop_path(session_id)?.try_exists()?)
}

fn read(path: &Path) -> Result<Option<Fence>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn record_commit(operation: OpId) -> Result<()> {
    crate::storage::write_json_secret(&witness(operation)?, &operation)
}

/// Both owner resume paths preserve the operation's proof before releasing
/// admission. A crash between these writes leaves a fence that can be released
/// again, not a retried command that could stop a newer turn.
pub(super) fn release(path: &Path) -> Result<()> {
    match read(path)? {
        Some(Fence::Governance { operation }) => record_commit(operation)?,
        Some(Fence::Local(_)) => {}
        None => return Ok(()),
    }
    fs::remove_file(path)?;
    Ok(())
}

pub(super) fn commit(path: &Path, session_id: &str, operation: Option<OpId>) -> Result<bool> {
    if let Some(operation) = operation {
        if governance_stop_committed(operation)? {
            return Ok(false);
        }
        match read(path)? {
            None => crate::storage::write_json(path, &Fence::Governance { operation })?,
            Some(Fence::Governance { operation: prior }) if prior == operation => {}
            Some(_) => record_commit(operation)?,
        }
    } else if !path.try_exists()? {
        crate::storage::write_json(path, &Fence::Local(session_id.to_owned()))?;
    }
    Ok(true)
}
