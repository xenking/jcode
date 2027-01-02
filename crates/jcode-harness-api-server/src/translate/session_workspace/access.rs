use super::super::{file_references::MAX_RECORD_BYTES, session_record_in};
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{Mode, OFlags, open, openat};
use serde::Deserialize;
use std::{
    fs::File,
    io::{BufReader, Read},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Permission {
    Git,
    Edit,
    ProjectMcp,
}

pub(super) struct Grant {
    kind: Permission,
    id: String,
    path: PathBuf,
    root: File,
    record: PathBuf,
    sessions: File,
}

#[derive(Deserialize)]
struct Record {
    id: String,
    working_dir: PathBuf,
    #[serde(default)]
    worker_isolation: jcode_session_types::WorkerIsolation,
    tool_allowlist: Option<Vec<String>>,
}

impl Record {
    fn permits_write(&self, required: &[&str]) -> bool {
        self.worker_isolation != jcode_session_types::WorkerIsolation::ReadOnly
            && self
                .tool_allowlist
                .as_ref()
                .is_none_or(|tools| tools.iter().any(|tool| required.contains(&tool.as_str())))
    }
}

fn directory(path: &Path) -> Result<File> {
    ensure!(
        path.is_absolute() && path.parent().is_some(),
        "expected an absolute non-root directory"
    );
    let mut dir = File::from(open(
        "/",
        OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    for part in path.components().skip(1) {
        let Component::Normal(name) = part else {
            bail!("invalid directory component");
        };
        dir = subdir(&dir, Path::new(name))?;
    }
    Ok(dir)
}

pub(super) fn subdir(dir: &File, name: &Path) -> Result<File> {
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    Ok(File::from(openat(dir, name, flags, Mode::empty())?))
}

pub(super) fn same_directory(left: &File, right: File) -> Result<()> {
    let a = left.metadata()?;
    let b = right.metadata()?;
    ensure!(
        a.dev() == b.dev() && a.ino() == b.ino(),
        "directory changed"
    );
    Ok(())
}

pub(super) fn bounded_file(parent: &File, file: &Path, cap: u64) -> Result<(File, u64)> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let f = File::from(openat(parent, file, flags, Mode::empty())?);
    let info = f.metadata()?;
    ensure!(
        info.is_file()
            && info.nlink() == 1
            && info.len() <= cap
            && info.uid() == rustix::process::geteuid().as_raw(),
        "expected a bounded, owned regular file"
    );
    Ok((f, info.len()))
}

pub(super) fn text(parent: &File, file: &Path, cap: u64) -> Result<String> {
    let (f, size) = bounded_file(parent, file, cap)?;
    let mut value = String::new();
    f.take(size + 1).read_to_string(&mut value)?;
    ensure!(value.len() as u64 == size, "file changed during read");
    Ok(value)
}

impl Grant {
    pub(super) fn configured(kind: Permission) -> Result<Option<Self>> {
        let prefix = match kind {
            Permission::Git => "JCODE_HARNESS_GIT",
            Permission::Edit => "JCODE_HARNESS_EDIT",
            Permission::ProjectMcp => return Ok(None),
        };
        let Some(id) = jcode_env::var_os(format!("{prefix}_SESSION")) else {
            return Ok(None);
        };
        let id = id
            .into_string()
            .map_err(|_| anyhow::anyhow!("session ID is not UTF-8"))?;
        let path = PathBuf::from(
            jcode_env::var_os(format!("{prefix}_ROOT")).context("missing workspace root")?,
        );
        let home = PathBuf::from(jcode_env::var_os("JCODE_HOME").context("missing session home")?);
        Self::bound(kind, &home, id, path).map(Some)
    }

    pub(super) fn bound(kind: Permission, home: &Path, id: String, path: PathBuf) -> Result<Self> {
        let record = session_record_in(home, &id).context("invalid session ID")?;
        if kind == Permission::Edit && (path.starts_with(home) || home.starts_with(&path)) {
            bail!("workspace overlaps session home");
        }
        let grant = Self {
            kind,
            root: directory(&path).context("workspace root unavailable")?,
            sessions: directory(record.parent().context("invalid session path")?)
                .context("session directory unavailable")?,
            id,
            path,
            record,
        };
        grant.check()?;
        Ok(grant)
    }

    pub(super) fn edit_root(&self, attached: &str) -> Result<File> {
        ensure!(self.kind == Permission::Edit, "editing not granted");
        self.authorize(attached)?;
        Ok(self.root.try_clone()?)
    }

    pub(super) fn git_dir(&self) -> Result<File> {
        ensure!(self.kind == Permission::Git, "Git not granted");
        subdir(&self.root, Path::new(".git"))
    }

    pub(super) fn checkout(&self, index: bool) -> Result<File> {
        ensure!(self.kind == Permission::Git, "Git not granted");
        let home = self
            .record
            .parent()
            .and_then(Path::parent)
            .context("invalid session home")?;
        ensure!(
            !self.path.starts_with(home) && !home.starts_with(&self.path),
            "session home overlaps checkout"
        );
        let record = self.check()?;
        if index {
            ensure!(record.permits_write(&["bash"]), "index updates not granted");
        }
        Ok(self.root.try_clone()?)
    }

    pub(super) fn matches(&self, attached: &str) -> bool {
        self.id == attached
    }

    pub(super) fn authorize(&self, attached: &str) -> Result<()> {
        ensure!(self.matches(attached), "session mismatch");
        self.check().map(|_| ())
    }

    fn check(&self) -> Result<Record> {
        let parent = self.record.parent().context("invalid session path")?;
        same_directory(&self.sessions, directory(parent)?)?;
        let leaf = Path::new(
            self.record
                .file_name()
                .context("missing session file name")?,
        );
        let (file, size) = bounded_file(&self.sessions, leaf, MAX_RECORD_BYTES)
            .context("session file unavailable")?;
        let mut reader = BufReader::new(file.take(size + 1));
        let record: Record =
            serde_json::from_reader(&mut reader).context("malformed session record")?;
        ensure!(
            reader.get_ref().limit() == 1,
            "session file changed during read"
        );
        ensure!(
            record.id == self.id && record.working_dir == self.path,
            "session workspace changed"
        );
        if self.kind == Permission::ProjectMcp {
            ensure!(
                record.worker_isolation.is_shared() && record.tool_allowlist.is_none(),
                "restricted sessions cannot manage project servers"
            );
        }
        if self.kind == Permission::Edit && !record.permits_write(&["edit", "write"]) {
            bail!("session disallows editing");
        }
        same_directory(&self.root, directory(&self.path)?)?;
        Ok(record)
    }
}
