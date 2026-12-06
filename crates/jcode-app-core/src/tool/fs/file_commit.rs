//! File-tool commits, separate from storage writes that maintain backups.
//!
//! Existing files use compare-then-rename, not an atomic filesystem CAS.
//! A writer that ignores Jcode's locks can still race the final syscall.

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File, Metadata, Permissions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;
use tempfile::NamedTempFile;
use tokio::sync::OwnedMutexGuard;

pub(super) struct FileLocks {
    _guards: Vec<OwnedMutexGuard<()>>,
}

type LockMap = Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>;

pub(super) async fn lock(path: &Path) -> FileLocks {
    lock_all(std::iter::once(path.to_owned())).await
}

pub(super) async fn lock_all(paths: impl IntoIterator<Item = PathBuf>) -> FileLocks {
    static LOCKS: OnceLock<LockMap> = OnceLock::new();
    let locks = LOCKS.get_or_init(Default::default);
    let mut keys: Vec<_> = paths
        .into_iter()
        .map(|path| target_path(&path).unwrap_or(path))
        .collect();
    keys.sort();
    keys.dedup();
    let mut guards = Vec::with_capacity(keys.len());
    for path in keys {
        let lock = {
            let mut map = locks.lock().unwrap_or_else(|error| error.into_inner());
            map.retain(|_, lock| Arc::strong_count(lock) > 1);
            map.entry(path).or_default().clone()
        };
        guards.push(lock.lock_owned().await);
    }
    FileLocks { _guards: guards }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileVersion {
    Absent,
    Present {
        len: u64,
        mtime: SystemTime,
        content_hash: [u8; 32],
    },
}

#[derive(Debug)]
struct WriteConflict {
    path: PathBuf,
    expected: FileVersion,
    found: FileVersion,
}

impl std::error::Error for WriteConflict {}

impl std::fmt::Display for WriteConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match (self.expected, self.found) {
            (FileVersion::Absent, FileVersion::Present { .. }) => "a file appeared",
            (FileVersion::Present { .. }, FileVersion::Absent) => "the file disappeared",
            (expected, found) if expected != found => "the file version differs",
            _ => "the path or its metadata differs",
        };
        write!(
            f,
            "{} changed while preparing the write ({reason}). Read it again before retrying.",
            self.path.display()
        )
    }
}

pub(super) struct FileSnapshot {
    path: PathBuf,
    target: PathBuf,
    link: Option<PathBuf>,
    version: FileVersion,
    permissions: Option<Permissions>,
}

pub(super) struct Mutation {
    snapshot: FileSnapshot,
    change: Change,
}

enum Change {
    Replace(Vec<u8>),
    Remove,
}

struct Staged {
    snapshot: FileSnapshot,
    temp: Option<NamedTempFile>,
}

pub(super) async fn observe(path: PathBuf) -> Result<(FileSnapshot, Option<Vec<u8>>)> {
    tokio::task::spawn_blocking(move || observe_inner(path)).await?
}

pub(super) async fn commit(
    locks: FileLocks,
    snapshot: FileSnapshot,
    new_bytes: Vec<u8>,
    protected_checkout: Option<PathBuf>,
) -> Result<()> {
    commit_all(locks, vec![snapshot.replace(new_bytes)], protected_checkout).await
}

/// Stage every replacement and check every preimage before changing a file.
/// After publication starts, stop on the first failure without rolling back
/// earlier changes. Rollback could overwrite another writer's work.
pub(super) async fn commit_all(
    locks: FileLocks,
    changes: Vec<Mutation>,
    protected_checkout: Option<PathBuf>,
) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    tokio::task::spawn_blocking(move || {
        // spawn_blocking can finish after the calling tool is cancelled.
        let _locks = locks;
        if let Some(cwd) = protected_checkout {
            check_checkout(&cwd, &changes)?;
        }
        let staged = changes
            .into_iter()
            .map(Mutation::stage)
            .collect::<Result<Vec<_>>>()?;
        if staged.len() > 1 {
            for item in &staged {
                item.validate()?;
            }
        }
        for (applied, item) in staged.into_iter().enumerate() {
            if let Err(error) = item.publish() {
                if applied == 0 {
                    return Err(error);
                }
                let message = format!("{error} {applied} earlier file changes were already published and were not rolled back.");
                return Err(error.context(message));
            }
        }
        Ok(())
    })
    .await?
}

fn check_checkout(cwd: &Path, changes: &[Mutation]) -> Result<()> {
    let cwd = fs::canonicalize(cwd)?;
    let root = cwd
        .ancestors()
        .find(|path| path.join(".git").exists())
        .unwrap_or(&cwd);
    for mutation in changes {
        let snapshot = &mutation.snapshot;
        let within_checkout = match mutation.change {
            Change::Replace(_) => snapshot.target.starts_with(root),
            // Removing a symlink writes to the entry's directory, not to its referent.
            Change::Remove => target_path(parent(&snapshot.path))?.starts_with(root),
        };
        anyhow::ensure!(
            !within_checkout,
            "This is a read-only worker: write reports or notes to scratch, not the checkout."
        );
    }
    Ok(())
}

pub(super) fn target_path(path: &Path) -> io::Result<PathBuf> {
    resolve_target(path, 40)
}

fn resolve_target(path: &Path, links_left: u8) -> io::Result<PathBuf> {
    match fs::canonicalize(path) {
        Ok(target) => return Ok(target),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if let Some(link) = read_link(path)? {
        if links_left == 0 {
            return Err(io::Error::other("too many symbolic links"));
        }
        return resolve_target(&parent(path).join(link), links_left - 1);
    }
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("missing file name"))?;
    Ok(resolve_target(parent(path), links_left)?.join(name))
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn read_link(path: &Path) -> io::Result<Option<PathBuf>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_symlink() => fs::read_link(path).map(Some),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn observe_inner(path: PathBuf) -> Result<(FileSnapshot, Option<Vec<u8>>)> {
    let link = read_link(&path)?;
    let target = target_path(&path)?;
    let mut snapshot = FileSnapshot {
        path,
        target,
        link,
        version: FileVersion::Absent,
        permissions: None,
    };
    let metadata = match fs::metadata(&snapshot.target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((snapshot, None)),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() {
        // A link to a directory has no bytes to version, but the link itself
        // is an entry that can be removed. `link` carries its identity.
        anyhow::ensure!(
            snapshot.link.is_some(),
            "not a regular file: {}",
            snapshot.path.display()
        );
        return Ok((snapshot, None));
    }
    let mut file = File::open(&snapshot.target)?;
    let metadata = file.metadata()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let content_hash = Sha256::digest(&bytes).into();
    snapshot.version = version(&metadata, content_hash)?;
    snapshot.permissions = Some(metadata.permissions());
    match fs::metadata(&snapshot.target) {
        Ok(current) if same_metadata(&metadata, &current)? => {}
        Ok(current) => return Err(snapshot.conflict(version(&current, content_hash)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(snapshot.conflict(FileVersion::Absent));
        }
        Err(error) => return Err(error.into()),
    }
    if bytes.len() as u64 != metadata.len()
        || target_path(&snapshot.path)? != snapshot.target
        || read_link(&snapshot.path)? != snapshot.link
    {
        return Err(snapshot.conflict(snapshot.version));
    }
    Ok((snapshot, Some(bytes)))
}

fn version(metadata: &Metadata, content_hash: [u8; 32]) -> io::Result<FileVersion> {
    Ok(FileVersion::Present {
        len: metadata.len(),
        mtime: metadata.modified()?,
        content_hash,
    })
}

fn same_metadata(before: &Metadata, after: &Metadata) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if before.ino() != after.ino()
            || before.dev() != after.dev()
            || before.ctime() != after.ctime()
            || before.ctime_nsec() != after.ctime_nsec()
        {
            return Ok(false);
        }
    }
    Ok(before.len() == after.len()
        && before.modified()? == after.modified()?
        && before.permissions() == after.permissions())
}

impl FileSnapshot {
    pub(super) fn target(&self) -> &Path {
        &self.target
    }

    pub(super) fn entry_exists(&self) -> bool {
        self.link.is_some() || self.version != FileVersion::Absent
    }

    pub(super) fn replace(self, bytes: Vec<u8>) -> Mutation {
        Mutation {
            snapshot: self,
            change: Change::Replace(bytes),
        }
    }

    pub(super) fn remove(self) -> Mutation {
        Mutation {
            snapshot: self,
            change: Change::Remove,
        }
    }

    fn conflict(&self, found: FileVersion) -> anyhow::Error {
        WriteConflict {
            path: self.path.clone(),
            expected: self.version,
            found,
        }
        .into()
    }

    fn validate(&self) -> Result<()> {
        let (found, _) = observe_inner(self.path.clone())?;
        if self.target != found.target
            || self.link != found.link
            || self.version != found.version
            || self.permissions != found.permissions
        {
            return Err(self.conflict(found.version));
        }
        Ok(())
    }
}

impl Mutation {
    fn stage(self) -> Result<Staged> {
        let temp = match self.change {
            Change::Replace(bytes) => {
                let dir = parent(&self.snapshot.target);
                fs::create_dir_all(dir)?;
                let mut builder = tempfile::Builder::new();
                builder.prefix(".jcode-write-");
                #[cfg(unix)]
                if self.snapshot.permissions.is_none() {
                    use std::os::unix::fs::PermissionsExt;
                    builder.permissions(Permissions::from_mode(0o666));
                }
                let mut temp = builder.tempfile_in(dir)?;
                temp.write_all(&bytes)?;
                if let Some(permissions) = &self.snapshot.permissions {
                    temp.as_file().set_permissions(permissions.clone())?;
                }
                temp.as_file().sync_all()?;
                Some(temp)
            }
            Change::Remove => None,
        };
        Ok(Staged {
            snapshot: self.snapshot,
            temp,
        })
    }
}

impl Staged {
    fn validate(&self) -> Result<()> {
        self.snapshot.validate()
    }

    fn publish(self) -> Result<()> {
        let destination = if self.temp.is_some() {
            &self.snapshot.target
        } else {
            &self.snapshot.path
        };
        let dir = parent(destination);
        #[cfg(unix)]
        let directory = File::open(dir)?;
        self.snapshot.validate()?;
        if let Some(temp) = self.temp {
            if self.snapshot.version == FileVersion::Absent {
                if let Err(error) = temp.persist_noclobber(destination) {
                    if error.error.kind() == io::ErrorKind::AlreadyExists {
                        let (found, _) = observe_inner(self.snapshot.path.clone())?;
                        return Err(self.snapshot.conflict(found.version));
                    }
                    return Err(error.error.into());
                }
            } else {
                temp.persist(destination).map_err(|error| error.error)?;
            }
        } else {
            // Delete the named entry, not a symlink's referent.
            fs::remove_file(destination)?;
        }
        #[cfg(unix)]
        directory.sync_all().with_context(|| {
            format!(
                "{} changed, but syncing its parent directory failed",
                destination.display()
            )
        })?;
        #[cfg(not(unix))]
        let _ = dir;
        Ok(())
    }
}

#[cfg(test)]
#[path = "file_commit/tests.rs"]
mod tests;
