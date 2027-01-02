//! Exact shape and content of one managed directory, including its local receipt.

use super::tree::{open_dir, read_file, same_directory};
use crate::remote::rig_skill::{
    Refusal,
    projection::{Receipt, sha256_hex},
    root::report_cleanup,
};
use jcode_sys::{geteuid, read_dir_names};
use std::{
    collections::BTreeMap,
    ffi::{CStr, CString},
    fs::File,
    io,
    os::unix::fs::MetadataExt,
};

pub(super) const RECEIPT: &CStr = c".rig-skill-receipt.json";
const MAX_MANIFEST: usize = 64 * 1024;
const MAX_FILE: usize = 1024 * 1024;

pub(super) struct Manifest {
    receipt: Receipt,
    entries: Directory,
}

type Directory = BTreeMap<CString, Entry>;

enum Entry {
    Directory(Directory),
    File(String),
}

impl Manifest {
    pub(super) fn from_receipt(receipt: Receipt) -> io::Result<Self> {
        let mut entries = Directory::new();
        for file in &receipt.files {
            insert(&mut entries, &file.path, file.sha256.clone())?;
        }
        entries.insert(
            RECEIPT.to_owned(),
            Entry::File(sha256_hex(&receipt.to_bytes()?)),
        );
        Ok(Self { receipt, entries })
    }

    pub(super) fn load_legacy(dir: &File) -> io::Result<Self> {
        let bytes = read_file(dir, RECEIPT, MAX_MANIFEST, false)?;
        let receipt: Receipt =
            serde_json::from_slice(&bytes).map_err(|_| io::ErrorKind::InvalidData)?;
        receipt
            .scope
            .validate(None)
            .map_err(|_| io::ErrorKind::InvalidData)?;
        receipt.validate().map_err(|_| io::ErrorKind::InvalidData)?;
        Self::from_receipt(receipt)
    }

    pub(super) fn belongs_to_install(&self, wanted: &Receipt) -> bool {
        self.receipt.scope == wanted.scope && self.receipt.name == wanted.name
    }

    pub(super) fn is_exact(&self, wanted: &Receipt) -> bool {
        self.receipt == *wanted
    }

    pub(super) fn clean(&self, dir: &File) -> bool {
        check(dir, &self.entries, self.receipt.scope.rig().is_some())
    }

    pub(super) fn matches_at(&self, parent: &File, name: &CStr, existing: &File) -> bool {
        open_dir(parent, name)
            .is_ok_and(|found| same_directory(existing, &found) && self.clean(&found))
    }

    /// The caller owns this hidden stage or has just verified its manifest.
    /// Unrelated entries are never recursively deleted.
    pub(super) fn discard(&self, parent: &File, stage: &CStr) {
        report_cleanup(remove_directory(parent, stage, &self.entries));
    }
}

fn insert(directory: &mut Directory, path: &str, digest: String) -> io::Result<()> {
    if let Some((parent, tail)) = path.split_once('/') {
        let entry = directory
            .entry(super::tree::c_name(parent)?)
            .or_insert_with(|| Entry::Directory(Directory::new()));
        let Entry::Directory(child) = entry else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        return insert(child, tail, digest);
    }
    if directory
        .insert(super::tree::c_name(path)?, Entry::File(digest))
        .is_some()
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

fn check(dir: &File, expected: &Directory, scoped: bool) -> bool {
    if !dir.metadata().is_ok_and(|meta| {
        meta.uid() == geteuid()
            && if scoped {
                meta.mode() & 0o7777 == 0o755
            } else {
                meta.mode() & 0o7022 == 0
            }
    }) {
        return false;
    }
    let Ok(names) = read_dir_names(dir, expected.len()) else {
        return false;
    };
    names.len() == expected.len()
        && names.iter().all(|name| match expected.get(name) {
            Some(Entry::Directory(entries)) => {
                open_dir(dir, name).is_ok_and(|child| check(&child, entries, scoped))
            }
            Some(Entry::File(digest)) => read_file(dir, name, MAX_FILE, scoped)
                .is_ok_and(|bytes| sha256_hex(&bytes) == *digest),
            None => false,
        })
}

fn remove_directory(parent: &File, stage: &CStr, entries: &Directory) -> io::Result<()> {
    let dir = open_dir(parent, stage)?;
    for (name, entry) in entries {
        report_cleanup(match entry {
            Entry::Directory(children) => remove_directory(&dir, name, children),
            Entry::File(_) => jcode_sys::unlinkat(&dir, name, 0),
        });
    }
    jcode_sys::unlinkat(parent, stage, libc::AT_REMOVEDIR)
}

pub(super) fn modified(name: &str, reason: &str) -> Refusal {
    Refusal::SkillConflict(format!("{name}: {reason}"))
}
