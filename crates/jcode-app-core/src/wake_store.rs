use anyhow::Result;
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

#[path = "reminder_queue.rs"]
pub(crate) mod reminders;

pub(crate) fn directory() -> Result<PathBuf> {
    Ok(crate::storage::jcode_dir()?.join("deferred-wakes"))
}

pub(crate) fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}
