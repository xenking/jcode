//! Write a checked projection under a verified root. Every directory, from `/`
//! down, is opened relative to its parent without following links, the skill
//! is staged beside `skills/`, and one no-replace rename publishes it, so the
//! skill directory is either absent or complete.

use super::Refusal;
use super::projection::{InstallRequest, Receipt, sha256_hex};
use jcode_sys::{
    dup, exists_at_nofollow, fchmod, mkdirat, open, openat, renameat_noreplace, unlinkat,
};
use std::{
    collections::BTreeSet,
    ffi::CString,
    fs::File,
    io::{self, Read, Write},
    path::{Component, Path},
    sync::atomic::{AtomicU64, Ordering},
};

/// Inside the installed skill. Request paths never start with a dot, so no
/// projected file can collide with it.
const RECEIPT: &str = ".rig-skill-receipt.json";
const STAGE_PREFIX: &str = ".rig-skill-stage-";
const DIR_FLAGS: i32 = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
/// Nonblocking, so a FIFO planted where a file should be cannot stall the open.
const READ_FLAGS: i32 = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
const CREATE_FLAGS: i32 =
    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
const MAX_READ_BYTES: u64 = 2 * 1024 * 1024;

/// Install `request` under its working directory, which the caller has
/// already matched to a grant. Returns the receipt now on disk.
pub(super) fn install(request: &InstallRequest) -> Result<Receipt, Refusal> {
    let root = open_root(&request.working_dir)?;
    let jcode = open_or_create_dir(&root, ".jcode")?;
    let skills = open_or_create_dir(&jcode, "skills")?;
    let name = c_name(&request.receipt.name)?;
    if let Some(receipt) = installed(&skills, &name, &request.receipt)? {
        return Ok(receipt);
    }
    let stage_name = stage_name();
    let stage = c_name(&stage_name)?;
    // Private while it fills. It becomes 0755 just before publishing.
    mkdirat(&jcode, &stage, 0o700)
        .map_err(|error| internal("create the staging directory", error))?;
    if let Err(error) = write_stage(&jcode, &stage, request) {
        discard_stage(&jcode, &stage, &request.receipt);
        return Err(internal("stage the skill", error));
    }
    match renameat_noreplace(&jcode, &stage, &skills, &name) {
        Ok(()) => {
            skills
                .sync_all()
                .map_err(|error| internal("sync skills", error))?;
            Ok(request.receipt.clone())
        }
        Err(error) => {
            discard_stage(&jcode, &stage, &request.receipt);
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(internal("publish the skill", error));
            }
            // Another install published first. It counts only if it is this one.
            installed(&skills, &name, &request.receipt)?.ok_or_else(|| {
                Refusal::Conflict("the skill directory changed during install".into())
            })
        }
    }
}

/// The receipt of an identical earlier install, `None` if nothing is there,
/// or a conflict for anything else. Never changes what it finds.
fn installed(skills: &File, name: &CString, wanted: &Receipt) -> Result<Option<Receipt>, Refusal> {
    let label = &wanted.name;
    if !exists_at_nofollow(skills, name).map_err(|error| internal("inspect skills", error))? {
        return Ok(None);
    }
    let dir = openat(skills, name, DIR_FLAGS, 0)
        .map_err(|_| Refusal::Conflict(format!("{label} exists and is not a skill directory")))?;
    let receipt = match read_at(&dir, RECEIPT) {
        Ok(bytes) => serde_json::from_slice::<Receipt>(&bytes)
            .map_err(|_| Refusal::Conflict(format!("{label} has an unreadable install receipt")))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(Refusal::Conflict(format!(
                "{label} already exists and was not installed by OpenRig; nothing was changed"
            )));
        }
        Err(_) => {
            return Err(Refusal::Conflict(format!(
                "{label} has an install receipt that is not a plain file"
            )));
        }
    };
    if receipt != *wanted {
        return Err(Refusal::Conflict(format!(
            "a different projection of {label} is installed and updates are not supported"
        )));
    }
    for file in &receipt.files {
        let unchanged =
            read_at(&dir, &file.path).is_ok_and(|bytes| sha256_hex(&bytes) == file.sha256);
        if !unchanged {
            return Err(Refusal::Conflict(format!(
                "{label}/{} was changed or removed after install",
                file.path
            )));
        }
    }
    Ok(Some(receipt))
}

fn write_stage(jcode: &File, stage: &CString, request: &InstallRequest) -> io::Result<()> {
    let stage = openat(jcode, stage, DIR_FLAGS, 0)?;
    for (file, content) in request.receipt.files.iter().zip(&request.contents) {
        write_file(&stage, &file.path, content)?;
    }
    write_file(&stage, RECEIPT, &request.receipt.to_bytes())?;
    fchmod(&stage, 0o755)?;
    stage.sync_all()
}

fn write_file(stage: &File, path: &str, content: &[u8]) -> io::Result<()> {
    let (dir, leaf) = parent_of(stage, path, true)?;
    let mut out = openat(&dir, &leaf, CREATE_FLAGS, 0o644)?;
    out.write_all(content)?;
    out.sync_all()?;
    dir.sync_all()
}

/// Read a relative path below `dir` without following any link.
fn read_at(dir: &File, path: &str) -> io::Result<Vec<u8>> {
    let (parent, leaf) = parent_of(dir, path, false)?;
    let file = openat(&parent, &leaf, READ_FLAGS, 0)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_READ_BYTES).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Open the root one component at a time from `/`, refusing any link or
/// `..` on the way, and hold it so later steps work relative to the directory
/// that was checked. A renamed ancestor cannot redirect a held descriptor.
fn open_root(path: &Path) -> Result<File, Refusal> {
    let denied = || Refusal::Denied("working_dir is not a usable canonical directory".into());
    let mut dir = open(c"/", DIR_FLAGS, 0).map_err(|_| denied())?;
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => {
                let name = CString::new(name.as_encoded_bytes()).map_err(|_| denied())?;
                dir = openat(&dir, &name, DIR_FLAGS, 0).map_err(|_| denied())?;
            }
            _ => return Err(denied()),
        }
    }
    Ok(dir)
}

/// Open a child directory, creating it if absent. A link or a file in its
/// place is refused and left alone.
fn open_or_create_dir(parent: &File, name: &str) -> Result<File, Refusal> {
    let c = c_name(name)?;
    match mkdirat(parent, &c, 0o755) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(internal(&format!("create {name}"), error)),
    }
    openat(parent, &c, DIR_FLAGS, 0).map_err(|error| match error.raw_os_error() {
        Some(libc::ELOOP | libc::ENOTDIR) => Refusal::Denied(format!(
            "{name} under working_dir is a link or not a directory"
        )),
        _ => internal(&format!("open {name}"), error),
    })
}

/// Remove what this install staged, relative to the held `.jcode`. Only the
/// entries it wrote are removed, so if anything else appeared there the
/// hidden stage stays behind. It is never published and never loaded.
fn discard_stage(jcode: &File, stage: &CString, receipt: &Receipt) {
    let Ok(dir) = openat(jcode, stage, DIR_FLAGS, 0) else {
        return;
    };
    let mut parents = BTreeSet::new();
    let paths = receipt.files.iter().map(|file| file.path.as_str());
    for path in paths.chain([RECEIPT]) {
        let _ = remove_at(&dir, path, 0);
        let mut prefix = path;
        while let Some((parent, _)) = prefix.rsplit_once('/') {
            parents.insert(parent);
            prefix = parent;
        }
    }
    // A child sorts after its parent, so reverse order empties children first.
    for parent in parents.iter().rev() {
        let _ = remove_at(&dir, parent, libc::AT_REMOVEDIR);
    }
    drop(dir);
    let _ = unlinkat(jcode, stage, libc::AT_REMOVEDIR);
}

fn remove_at(dir: &File, path: &str, flags: i32) -> io::Result<()> {
    let (parent, leaf) = parent_of(dir, path, false)?;
    unlinkat(&parent, &leaf, flags)
}

/// The directory holding `path` below `dir`, reached without following any
/// link and created on the way when `create` is set, plus the last name.
fn parent_of(dir: &File, path: &str, create: bool) -> io::Result<(File, CString)> {
    let mut components = path.split('/');
    let leaf = c_string(components.next_back().unwrap_or_default())?;
    let mut current = dup(dir)?;
    for component in components {
        let component = c_string(component)?;
        if create {
            match mkdirat(&current, &component, 0o755) {
                Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
                _ => {}
            }
        }
        current = openat(&current, &component, DIR_FLAGS, 0)?;
    }
    Ok((current, leaf))
}

fn stage_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{STAGE_PREFIX}{}-{nanos}-{sequence}", std::process::id())
}

fn c_string(name: &str) -> io::Result<CString> {
    CString::new(name).map_err(|_| io::ErrorKind::InvalidInput.into())
}

fn c_name(name: &str) -> Result<CString, Refusal> {
    c_string(name).map_err(|_| Refusal::Invalid(format!("{name:?} is not a valid name")))
}

fn internal(action: &str, error: io::Error) -> Refusal {
    Refusal::Internal(format!("could not {action}: {error}"))
}
