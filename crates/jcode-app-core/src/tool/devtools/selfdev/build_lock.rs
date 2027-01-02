use crate::storage;
use anyhow::Result;
use std::path::PathBuf;

// Keep the inode stable. Unlinking a released lock can strand a queued
// builder on the old inode while a third builder locks a new file.
pub(super) struct BuildLockGuard {
    _file: std::fs::File,
}

impl BuildLockGuard {
    pub(super) fn path_for_scope(worktree_scope: &str) -> Result<PathBuf> {
        let dir = storage::jcode_dir()?.join("selfdev-build-locks");
        storage::ensure_dir(&dir)?;
        Ok(dir.join(format!("{}.lock", worktree_scope)))
    }

    pub(super) fn try_acquire(worktree_scope: &str) -> Result<Option<Self>> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(Self::path_for_scope(worktree_scope)?)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }
}
