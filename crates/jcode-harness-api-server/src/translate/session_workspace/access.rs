use super::BridgeState;
use rustix::fs::{Mode, OFlags, open, openat};
use serde::Deserialize;
use std::{
    fs::File,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Permission {
    Git,
    Edit,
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
    tool_allowlist: Option<Vec<String>>,
    #[serde(default)]
    read_only: bool,
}

fn directory(path: &Path) -> Option<File> {
    if !path.is_absolute() || path.parent().is_none() {
        return None;
    }
    let mut dir = File::from(open("/", OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).ok()?);
    for part in path.components().skip(1) {
        let Component::Normal(name) = part else {
            return None;
        };
        dir = subdir(&dir, Path::new(name))?;
    }
    Some(dir)
}

pub(super) fn subdir(dir: &File, name: &Path) -> Option<File> {
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    openat(dir, name, flags, Mode::empty()).ok().map(File::from)
}

pub(super) fn same_directory(left: &File, right: File) -> Option<()> {
    let a = left.metadata().ok()?;
    let b = right.metadata().ok()?;
    (a.dev() == b.dev() && a.ino() == b.ino()).then_some(())
}

pub(super) fn text(parent: &File, file: &Path, cap: u64) -> Option<String> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let f = File::from(openat(parent, file, flags, Mode::empty()).ok()?);
    let info = f.metadata().ok()?;
    if !info.is_file()
        || info.nlink() != 1
        || info.len() > cap
        || info.uid() != rustix::process::geteuid().as_raw()
    {
        return None;
    }
    let mut value = String::new();
    f.take(cap + 1).read_to_string(&mut value).ok()?;
    (value.len() as u64 == info.len()).then_some(value)
}

impl Grant {
    pub(super) fn configured(kind: Permission) -> Option<Self> {
        let prefix = match kind {
            Permission::Git => "JCODE_HARNESS_GIT",
            Permission::Edit => "JCODE_HARNESS_EDIT",
        };
        let id = jcode_env::var(format!("{prefix}_SESSION")).ok()?;
        let path = PathBuf::from(jcode_env::var_os(format!("{prefix}_ROOT"))?);
        let home = PathBuf::from(jcode_env::var_os("JCODE_HOME")?);
        let record = BridgeState::session_record_path(&id)?;
        if kind == Permission::Edit && (path.starts_with(&home) || home.starts_with(&path)) {
            return None;
        }
        let grant = Self {
            kind,
            root: directory(&path)?,
            sessions: directory(record.parent()?)?,
            id,
            path,
            record,
        };
        grant.check()?;
        Some(grant)
    }

    pub(super) fn root(&self) -> &File {
        &self.root
    }

    pub(super) fn permits(&self, attached: &str) -> bool {
        self.id == attached && self.check().is_some()
    }

    fn check(&self) -> Option<()> {
        same_directory(&self.sessions, directory(self.record.parent()?)?)?;
        let leaf = Path::new(self.record.file_name()?);
        let value = text(&self.sessions, leaf, 4 * 1024 * 1024)?;
        let record: Record = serde_json::from_str(&value).ok()?;
        if record.id != self.id || record.working_dir != self.path {
            return None;
        }
        if self.kind == Permission::Edit
            && (record.read_only
                || record.tool_allowlist.is_some_and(|names| {
                    !names
                        .iter()
                        .any(|name| matches!(name.as_str(), "edit" | "write"))
                }))
        {
            return None;
        }
        same_directory(&self.root, directory(&self.path)?)
    }
}
