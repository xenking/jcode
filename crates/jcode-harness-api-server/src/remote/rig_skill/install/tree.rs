//! All skill paths are traversed from held descriptors; no links are followed.

use crate::remote::rig_skill::{
    Refusal,
    projection::{InstallRequest, valid_component},
    root::{CREATE_FLAGS, DIR_FLAGS, READ_FLAGS, Root},
};
use jcode_sys::{dup, fchmod, geteuid, mkdirat, openat};
use std::{
    ffi::{CStr, CString},
    fs::File,
    io::{self, Read, Write},
    os::{fd::AsFd, unix::fs::MetadataExt},
};

pub(super) const PROJECTED: &CStr = c".agents";
pub(super) const LEGACY: &CStr = c".jcode";
const SKILLS: &CStr = c"skills";

pub(super) struct SkillTree {
    base: File,
    skills: File,
}

impl SkillTree {
    pub(super) fn open(root: &Root, folder: &CStr, create: bool) -> Result<Option<Self>, Refusal> {
        let Some(base) = child(root, folder, create)? else {
            return Ok(None);
        };
        let Some(skills) = child(&base, SKILLS, create)? else {
            return Ok(None);
        };
        if create {
            root.sync_all()
                .map_err(|error| internal("sync projection root", error))?;
            base.sync_all()
                .map_err(|error| internal("sync projection base", error))?;
        }
        Ok(Some(Self { base, skills }))
    }

    pub(super) fn recheck(&self, root: &Root, folder: &CStr) -> Result<(), Refusal> {
        match Self::open(root, folder, false)? {
            Some(current)
                if same_directory(&self.base, &current.base)
                    && same_directory(&self.skills, &current.skills) =>
            {
                Ok(())
            }
            _ => Err(Refusal::SkillConflict(
                "skills parent changed during mutation".into(),
            )),
        }
    }

    pub(super) fn base(&self) -> &File {
        &self.base
    }

    pub(super) fn skills(&self) -> &File {
        &self.skills
    }

    pub(super) fn sync(&self) -> Result<(), Refusal> {
        self.skills
            .sync_all()
            .and_then(|()| self.base.sync_all())
            .map_err(|error| internal("sync skill tree", error))
    }

    pub(super) fn open_skill(&self, name: &CStr) -> io::Result<Option<File>> {
        match open_dir(&self.skills, name) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn child(parent: impl AsFd, name: &CStr, create: bool) -> Result<Option<File>, Refusal> {
    if create {
        match mkdirat(&parent, name, 0o755) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(internal("create skills parent", error)),
        }
    }
    match open_dir(parent, name) {
        Ok(dir) => {
            let meta = dir
                .metadata()
                .map_err(|error| internal("inspect skills parent", error))?;
            if meta.uid() != geteuid() || meta.mode() & 0o7022 != 0 {
                return Err(Refusal::Denied(
                    "skills parent has invalid ownership or permissions".into(),
                ));
            }
            Ok(Some(dir))
        }
        Err(error) if !create && error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
            Err(Refusal::Denied(format!(
                "skills parent {name:?} is a link or not a directory"
            )))
        }
        Err(error) => Err(internal("open skills parent", error)),
    }
}

pub(super) fn same_directory(a: &File, b: &File) -> bool {
    a.metadata()
        .and_then(|a| {
            b.metadata()
                .map(|b| (a.dev(), a.ino()) == (b.dev(), b.ino()))
        })
        .unwrap_or(false)
}

pub(super) fn open_dir(parent: impl AsFd, name: &CStr) -> io::Result<File> {
    openat(parent, name, DIR_FLAGS, 0)
}

pub(super) fn read_file(
    dir: &File,
    name: &CStr,
    limit: usize,
    scoped: bool,
) -> io::Result<Vec<u8>> {
    let mut file = openat(dir, name, READ_FLAGS, 0)?;
    let meta = file.metadata()?;
    let mode = meta.mode();
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != geteuid()
        || meta.len() > limit as u64
        || (if scoped {
            mode & 0o7777 != 0o644
        } else {
            mode & 0o7022 != 0
        })
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    if bytes.len() > limit
        || (meta.ctime(), meta.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

pub(super) fn write_stage(
    base: &File,
    stage: &CStr,
    request: &InstallRequest,
    receipt_name: &CStr,
) -> io::Result<()> {
    let dir = open_dir(base, stage)?;
    for (file, bytes) in request.receipt.files.iter().zip(&request.contents) {
        let mut parent = dup(&dir)?;
        let mut components = file.path.split('/');
        let leaf = c_name(components.next_back().ok_or(io::ErrorKind::InvalidInput)?)?;
        for component in components {
            let name = c_name(component)?;
            match mkdirat(&parent, &name, 0o755) {
                Ok(()) => parent.sync_all()?,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            parent = open_dir(&parent, &name)?;
            fchmod(&parent, 0o755)?;
        }
        write_file(&parent, &leaf, bytes)?;
    }
    write_file(&dir, receipt_name, &request.receipt.to_bytes()?)?;
    fchmod(&dir, 0o755)?;
    dir.sync_all()
}

fn write_file(parent: &File, name: &CStr, bytes: &[u8]) -> io::Result<()> {
    let mut file = openat(parent, name, CREATE_FLAGS, 0o600)?;
    file.write_all(bytes)?;
    fchmod(&file, 0o644)?;
    file.sync_all()?;
    parent.sync_all()
}

pub(super) fn c_name(name: &str) -> io::Result<CString> {
    if !valid_component(name) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    CString::new(name).map_err(|_| io::ErrorKind::InvalidInput.into())
}

pub(super) fn internal(action: &str, error: io::Error) -> Refusal {
    Refusal::Internal(format!("could not {action}: {error}"))
}
