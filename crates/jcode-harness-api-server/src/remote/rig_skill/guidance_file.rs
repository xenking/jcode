//! Descriptor-relative publication of a checked guidance merge.

use super::root::{CREATE_FLAGS, READ_FLAGS, Root, stage_name};
use super::{Refusal, RigSkillAccess, grants::Mutation, guidance::MergeRequest};
use jcode_sys::{
    fchmod, geteuid, openat, renameat, renameat_noreplace, try_lock_exclusive, unlinkat,
};
use std::{
    ffi::CString,
    fs::Metadata,
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
};

const TARGET: &std::ffi::CStr = c"AGENTS.md";
const MAX_FILE: usize = 2 * 1024 * 1024;

pub(super) fn merge(access: &RigSkillAccess, request: &MergeRequest) -> Result<String, Refusal> {
    let authorize = || {
        access.authorize(
            Mutation::Guidance,
            &request.seat,
            &request.generation,
            &request.working_dir,
        )
    };
    let root = authorize()?;
    let meta = root.metadata().map_err(filesystem)?;
    if meta.uid() != geteuid() || meta.mode() & 0o022 != 0 {
        return Err(Refusal::Denied(
            "guidance root must be daemon-owned and not group- or world-writable".into(),
        ));
    }
    if !try_lock_exclusive(&root).map_err(filesystem)? {
        return Err(Refusal::Conflict("another guidance merge is active".into()));
    }
    let before = snapshot(&root)?;
    let (digest, output) =
        request.merge(before.as_ref().map_or(&[], |file| file.bytes.as_slice()))?;
    let Some(output) = output else {
        return Ok(digest);
    };
    if output.len() > MAX_FILE {
        return Err(Refusal::Conflict("merged AGENTS.md exceeds 2 MiB".into()));
    }
    let mode = before
        .as_ref()
        .map_or(0o600, |file| file.stamp.mode & 0o777);
    let stage = Stage::write(&root, &output, mode)?;
    if !root.same_directory(&authorize()?) {
        return Err(Refusal::Denied("working_dir changed during merge".into()));
    }
    if snapshot(&root)? != before {
        return Err(Refusal::Conflict("AGENTS.md changed during merge".into()));
    }
    stage.publish(before.is_some())?;
    Ok(digest)
}

#[derive(PartialEq, Eq)]
struct Snapshot {
    bytes: Vec<u8>,
    stamp: Stamp,
}

#[derive(PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    mode: u32,
    changed: (i64, i64),
}

fn stamp(meta: &Metadata) -> Result<Stamp, Refusal> {
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != geteuid() || meta.mode() & 0o7022 != 0
    {
        return Err(Refusal::Conflict(
            "AGENTS.md must be a regular, single-link, daemon-owned file with safe permissions"
                .into(),
        ));
    }
    Ok(Stamp {
        device: meta.dev(),
        inode: meta.ino(),
        mode: meta.mode(),
        changed: (meta.ctime(), meta.ctime_nsec()),
    })
}

fn snapshot(dir: &Root) -> Result<Option<Snapshot>, Refusal> {
    let mut file = match openat(dir, TARGET, READ_FLAGS, 0) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(Refusal::Conflict("AGENTS.md is a symbolic link".into()));
        }
        Err(error) => return Err(filesystem(error)),
    };
    let meta = file.metadata().map_err(filesystem)?;
    let original_stamp = stamp(&meta)?;
    if meta.len() > MAX_FILE as u64 {
        return Err(Refusal::Conflict("AGENTS.md exceeds 2 MiB".into()));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take((MAX_FILE + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(filesystem)?;
    if bytes.len() > MAX_FILE || stamp(&file.metadata().map_err(filesystem)?)? != original_stamp {
        return Err(Refusal::Conflict(
            "AGENTS.md changed while being read".into(),
        ));
    }
    Ok(Some(Snapshot {
        bytes,
        stamp: original_stamp,
    }))
}

struct Stage<'a> {
    dir: &'a Root,
    name: CString,
    published: bool,
}

impl<'a> Stage<'a> {
    fn write(dir: &'a Root, output: &[u8], mode: u32) -> Result<Self, Refusal> {
        let name = stage_name(".rig-agents-stage-");
        let mut file = openat(dir, &name, CREATE_FLAGS, 0o600).map_err(filesystem)?;
        let stage = Self {
            dir,
            name,
            published: false,
        };
        file.write_all(output).map_err(filesystem)?;
        fchmod(&file, mode).map_err(filesystem)?;
        file.sync_all().map_err(filesystem)?;
        Ok(stage)
    }

    fn publish(mut self, replace: bool) -> Result<(), Refusal> {
        // POSIX has no conditional replacement of an existing inode. The caller
        // holds the receiver lock and compares the file again immediately before
        // rename. Editors bypassing this lock must not race the final rename.
        let result = if replace {
            renameat(self.dir, &self.name, self.dir, TARGET)
        } else {
            renameat_noreplace(self.dir, &self.name, self.dir, TARGET)
        };
        match result {
            Ok(()) => self.published = true,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Err(Refusal::Conflict("AGENTS.md appeared during merge".into()));
            }
            Err(error) => return Err(filesystem(error)),
        }
        self.dir.sync_all().map_err(filesystem)
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if !self.published {
            let _ = unlinkat(self.dir, &self.name, 0);
        }
    }
}

fn filesystem(error: io::Error) -> Refusal {
    Refusal::Internal(format!("could not update AGENTS.md: {error}"))
}
