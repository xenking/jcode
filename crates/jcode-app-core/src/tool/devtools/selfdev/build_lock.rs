use crate::storage;
use anyhow::Result;
use std::path::PathBuf;

pub(super) struct BuildLockGuard {
    file: Option<std::fs::File>,
    path: PathBuf,
}

impl Drop for BuildLockGuard {
    fn drop(&mut self) {
        // Windows does not allow deleting an open lock file. Close the handle
        // before unlinking so self-dev builds do not leave a permanent lock.
        self.file.take();
        if let Err(error) = std::fs::remove_file(&self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            crate::logging::warn(&format!("Could not remove self-dev build lock: {error}"));
        }
    }
}

impl BuildLockGuard {
    pub(super) fn path_for_scope(worktree_scope: &str) -> Result<PathBuf> {
        let dir = storage::jcode_dir()?.join("selfdev-build-locks");
        storage::ensure_dir(&dir)?;
        Ok(dir.join(format!("{}.lock", worktree_scope)))
    }

    #[cfg(unix)]
    pub(super) fn try_acquire(worktree_scope: &str) -> Result<Option<Self>> {
        use std::fs::OpenOptions;

        let path = Self::path_for_scope(worktree_scope)?;
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        if jcode_sys::flock(&file, libc::LOCK_EX | libc::LOCK_NB).is_ok() {
            Ok(Some(Self {
                file: Some(file),
                path,
            }))
        } else {
            Ok(None)
        }
    }

    #[cfg(not(unix))]
    pub(super) fn try_acquire(worktree_scope: &str) -> Result<Option<Self>> {
        use std::fs::OpenOptions;

        let path = Self::path_for_scope(worktree_scope)?;
        match OpenOptions::new().create_new(true).write(true).open(&path) {
            Ok(file) => Ok(Some(Self {
                file: Some(file),
                path,
            })),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
            Err(err) => Err(err.into()),
        }
    }
}
