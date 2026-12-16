use std::{
    collections::HashMap,
    fs::{self, DirBuilder, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use anyhow::{Context, Result, ensure};

pub(super) const RETENTION: Duration = Duration::from_secs(60 * 60);
const QUOTA_BYTES: u64 = 2 << 30;
const QUOTA_OBJECTS: usize = 128;

/// One private, bounded staging area. Active entries reserve their full
/// size and cannot be opened twice or reaped while a transfer owns them.
pub(super) struct Space {
    root: PathBuf,
    active: Mutex<HashMap<PathBuf, u64>>,
}

impl Space {
    pub(super) fn open(root: PathBuf) -> Result<Arc<Self>> {
        private_dir(&root)?;
        Ok(Arc::new(Self {
            root,
            active: Mutex::default(),
        }))
    }

    pub(super) fn entry(&self, key: impl AsRef<Path>) -> PathBuf {
        self.root.join(key)
    }

    pub(super) fn reserve(self: &Arc<Self>, dir: PathBuf, bytes: u64) -> Result<Reservation> {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        ensure!(
            !active.contains_key(&dir),
            "blob transfer already in progress"
        );
        let (other_count, other_bytes) = self.sweep(&active, Some(&dir))?;
        ensure!(
            other_count < QUOTA_OBJECTS,
            "blob staging entry quota exceeded"
        );
        ensure!(
            other_bytes.saturating_add(bytes) <= QUOTA_BYTES,
            "blob staging byte quota exceeded"
        );
        private_dir(&dir)?;
        active.insert(dir.clone(), bytes);
        Ok(Reservation {
            dir,
            space: self.clone(),
        })
    }

    pub(super) fn reap(&self) -> Result<()> {
        self.sweep(
            &self.active.lock().unwrap_or_else(PoisonError::into_inner),
            None,
        )?;
        Ok(())
    }

    /// Pin an already sealed offer without changing its expiry or quota.
    pub(super) fn pin(self: &Arc<Self>, dir: PathBuf, bytes: u64) -> Result<Reservation> {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        ensure!(
            !active.contains_key(&dir),
            "blob transfer already in progress"
        );
        active.insert(dir.clone(), bytes);
        Ok(Reservation {
            dir,
            space: self.clone(),
        })
    }

    fn sweep(&self, active: &HashMap<PathBuf, u64>, except: Option<&Path>) -> Result<(usize, u64)> {
        let mut count = active.len();
        let mut size = active.values().copied().sum::<u64>();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let dir = entry.path();
            if !entry.file_type()?.is_dir() || active.contains_key(&dir) {
                continue;
            }
            let metadata = match dir.join("payload").metadata() {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    fs::remove_dir_all(&dir)?;
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if metadata
                .modified()?
                .elapsed()
                .is_ok_and(|age| age >= RETENTION)
            {
                fs::remove_dir_all(&dir)?;
            } else if except != Some(dir.as_path()) {
                count += 1;
                size = size.saturating_add(metadata.len());
            }
        }
        Ok((count, size))
    }
}

pub(super) struct Reservation {
    dir: PathBuf,
    space: Arc<Space>,
}

impl Reservation {
    pub(super) fn payload(&self) -> PathBuf {
        self.dir.join("payload")
    }

    pub(super) fn permit(&self) -> PathBuf {
        self.dir.join("permit.json")
    }

    pub(super) fn remove_empty_entry(self) -> Result<()> {
        fs::remove_dir(&self.dir).context("remove completed blob staging entry")?;
        Ok(())
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.space
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.dir);
    }
}

pub(super) fn private_dir(path: &Path) -> Result<()> {
    let mut dir = DirBuilder::new();
    dir.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
    dir.create(path)?;
    Ok(())
}

pub(super) fn payload_file(path: &Path) -> Result<File> {
    let mut file = OpenOptions::new();
    file.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut file, 0o600);
    Ok(file.open(path)?)
}
