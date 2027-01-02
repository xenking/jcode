//! A non-symlink directory opened from `/`, with identity for each ancestor.

use super::Refusal;
use jcode_sys::{flock, geteuid, open, openat};
use std::{
    ffi::CString,
    fs::File,
    io,
    os::fd::{AsFd, BorrowedFd},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub(super) const DIR_FLAGS: i32 =
    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
pub(super) const READ_FLAGS: i32 =
    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
pub(super) const CREATE_FLAGS: i32 =
    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;

type Identity = (u64, u64);

pub(super) struct Root {
    dir: File,
    identity: Identity,
    ancestors: Vec<Identity>,
}

impl Root {
    pub(super) fn open(path: &Path) -> Result<Self, Refusal> {
        Self::open_path(path).map_err(|_| {
            Refusal::Denied("an OpenRig grant root is not a usable canonical directory".into())
        })
    }

    fn open_path(path: &Path) -> io::Result<Self> {
        let mut parts = path.components();
        if parts.next() != Some(Component::RootDir)
            || path.components().collect::<PathBuf>().as_os_str() != path.as_os_str()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut dir = open(c"/", DIR_FLAGS, 0)?;
        let mut ancestors = Vec::new();
        for component in parts {
            let Component::Normal(name) = component else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            ancestors.push(identity(&dir)?);
            let name = CString::new(name.as_encoded_bytes())?;
            dir = openat(&dir, &name, DIR_FLAGS, 0)?;
        }
        let identity = identity(&dir)?;
        Ok(Self {
            dir,
            identity,
            ancestors,
        })
    }

    pub(super) fn metadata(&self) -> io::Result<std::fs::Metadata> {
        self.dir.metadata()
    }

    pub(super) fn lock(&self) -> Result<(), Refusal> {
        let metadata = self.metadata().map_err(root_io)?;
        if metadata.uid() != geteuid() || metadata.mode() & 0o022 != 0 {
            return Err(Refusal::Denied(
                "projection root must be daemon-owned and not group- or world-writable".into(),
            ));
        }
        loop {
            match flock(self, libc::LOCK_EX) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => return result.map_err(root_io),
            }
        }
    }

    pub(super) fn sync_all(&self) -> io::Result<()> {
        self.dir.sync_all()
    }

    pub(super) fn same_directory(&self, other: &Self) -> bool {
        self.identity == other.identity
    }

    /// Inode checks catch case-folded spellings even when paths compare unequal.
    pub(super) fn overlaps(&self, other: &Self) -> bool {
        self.same_directory(other)
            || self.ancestors.contains(&other.identity)
            || other.ancestors.contains(&self.identity)
    }
}

fn root_io(error: io::Error) -> Refusal {
    Refusal::Internal(format!("could not lock projection root: {error}"))
}

impl AsFd for Root {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.dir.as_fd()
    }
}

fn identity(dir: &File) -> io::Result<Identity> {
    let metadata = dir.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

pub(super) fn stage_name(prefix: &str) -> io::Result<CString> {
    if prefix.is_empty() || prefix.contains('/') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    CString::new(format!("{prefix}{}-{nanos}-{sequence}", std::process::id()))
        .map_err(|_| io::ErrorKind::InvalidInput.into())
}

// Cleanup may follow a committed rename. Report failures without invalidating
// the operation receipt or including local paths in diagnostics.
pub(super) fn report_cleanup(result: io::Result<()>) {
    if let Err(error) = result
        && error.kind() != io::ErrorKind::NotFound
    {
        diag!("OpenRig staging cleanup failed ({:?})", error.kind());
    }
}
