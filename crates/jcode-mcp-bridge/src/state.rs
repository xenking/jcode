use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

/// Minimal persisted task identity metadata.
/// Stores NO mirrored live session state and NO credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub session_id: String,
    pub pre_submit_msg_count: usize,
    pub submitted: bool,
    pub prompt_sha256: String,
    pub created_at_ms: i64,
}

/// Concurrency-safe `0600` JSON task-identity store backed by an in-process
/// mutex, an OS advisory lock file (`<state_file>.lock`), and atomic renames.
pub struct TaskStore {
    path: PathBuf,
    lock_path: PathBuf,
    in_proc: Mutex<()>,
}

/// Active exclusive lock over the task store (both in-process and cross-process).
pub struct TaskStoreLock<'a> {
    store: &'a TaskStore,
    _file: File,
    _in_proc: MutexGuard<'a, ()>,
}

impl TaskStore {
    pub fn new(path: PathBuf) -> Self {
        let mut lock_os = path.as_os_str().to_os_string();
        lock_os.push(".lock");
        Self {
            path,
            lock_path: PathBuf::from(lock_os),
            in_proc: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Acquire exclusive in-process + OS file lock.
    pub fn lock(&self) -> Result<TaskStoreLock<'_>> {
        let guard = self
            .in_proc
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ensure_parent_dir(&self.lock_path)?;
        let file = open_private_rw(&self.lock_path)
            .with_context(|| format!("failed to open lock file {}", self.lock_path.display()))?;
        file.lock()
            .with_context(|| format!("failed to acquire file lock {}", self.lock_path.display()))?;
        Ok(TaskStoreLock {
            store: self,
            _file: file,
            _in_proc: guard,
        })
    }

    /// Read a single task record under the store lock.
    pub fn get(&self, task_id: &str) -> Result<Option<TaskRecord>> {
        let guard = self.lock()?;
        let map = guard.load_all()?;
        Ok(map.get(task_id).cloned())
    }
}

impl TaskStoreLock<'_> {
    pub fn load_all(&self) -> Result<BTreeMap<String, TaskRecord>> {
        match fs::read_to_string(&self.store.path) {
            Ok(raw) if raw.trim().is_empty() => Ok(BTreeMap::new()),
            Ok(raw) => serde_json::from_str(&raw).with_context(|| {
                format!(
                    "failed to parse task state file {}",
                    self.store.path.display()
                )
            }),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(err) => Err(err).with_context(|| {
                format!(
                    "failed to read task state file {}",
                    self.store.path.display()
                )
            }),
        }
    }

    pub fn save_all(&self, records: &BTreeMap<String, TaskRecord>) -> Result<()> {
        ensure_parent_dir(&self.store.path)?;
        let json = serde_json::to_vec_pretty(records)?;

        let parent = self.store.path.parent().unwrap_or_else(|| Path::new("."));
        let file_name = self
            .store
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("tasks.json");
        let tmp_path = parent.join(format!(
            ".{file_name}.tmp.{}.{}",
            std::process::id(),
            Uuid::new_v4()
        ));

        let write_result = (|| -> Result<()> {
            let mut tmp = open_private_create_new(&tmp_path)?;
            tmp.write_all(&json)?;
            tmp.write_all(b"\n")?;
            tmp.sync_all()?;
            enforce_mode_0600(&tmp_path)?;
            fs::rename(&tmp_path, &self.store.path)?;
            Ok(())
        })();

        if write_result.is_err()
            && let Err(err) = fs::remove_file(&tmp_path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "jcode-mcp-bridge: failed to remove temporary state file {}: {err}",
                tmp_path.display()
            );
        }
        write_result.with_context(|| {
            format!(
                "failed to atomically write task state file {}",
                self.store.path.display()
            )
        })
    }
}

pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn ensure_parent_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    Ok(())
}

fn open_private_rw(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let file = opts.open(path)?;
    enforce_mode_0600(path)?;
    Ok(file)
}

fn open_private_create_new(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(path)
}

fn enforce_mode_0600(
    #[cfg_attr(not(unix), allow(unused_variables))] path: &Path,
) -> std::io::Result<()> {
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}
