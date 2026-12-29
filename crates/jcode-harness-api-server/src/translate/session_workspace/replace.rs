use super::access::{same_directory, subdir};
use anyhow::{Context, Result, ensure};
use rustix::fs::{
    AtFlags, FlockOperation, Mode, OFlags, Stat, flock, fstat, openat, renameat, statat, unlinkat,
};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, Permissions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

const MAX_BYTES: usize = 1024 * 1024;

fn parent(root: &File, components: &[&str]) -> Result<File> {
    let mut dir = root.try_clone()?;
    for part in components {
        dir = subdir(&dir, Path::new(part)).context("Folder changed")?;
    }
    Ok(dir)
}

fn open(dir: &File, name: &str) -> Result<File> {
    let flags = OFlags::RDWR | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = File::from(openat(dir, name, flags, Mode::empty())?);
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && !meta.permissions().readonly()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o7000 == 0
            && meta.len() <= MAX_BYTES as u64,
        "Expected an owned writable file"
    );
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    ensure!(
        rustix::fs::flistxattr(&file, &mut [0_u8; 1][..])? == 0,
        "Unsupported extended attributes"
    );
    Ok(file)
}

fn read(file: &File) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_BYTES && !bytes.contains(&0) && std::str::from_utf8(&bytes).is_ok(),
        "Expected UTF-8 text"
    );
    Ok(bytes)
}

fn unchanged(dir: &File, name: &str, expected: &Stat) -> Result<()> {
    let now = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    ensure!(
        now.st_nlink == 1
            && now.st_dev == expected.st_dev
            && now.st_ino == expected.st_ino
            && now.st_uid == expected.st_uid
            && now.st_gid == expected.st_gid
            && now.st_mode == expected.st_mode,
        "File changed"
    );
    Ok(())
}

fn discard(dir: &File, name: &str, replacement: &File) -> Result<()> {
    let created = fstat(replacement)?;
    if created.st_nlink != 0 {
        unchanged(dir, name, &created)?;
        unlinkat(dir, name, AtFlags::empty())?;
    }
    Ok(())
}

pub(super) fn verify_or_replace(
    root: &File,
    path: &str,
    expected_sha256: &str,
    content: Option<&str>,
    authorize: impl Fn() -> Result<()>,
) -> Result<()> {
    ensure!(
        path.len() <= 4096
            && !path.chars().any(char::is_control)
            && path
                .split('/')
                .all(|p| !p.is_empty() && !p.starts_with('.')),
        "Expected a visible relative path"
    );
    ensure!(
        content.is_none_or(|s| s.len() <= MAX_BYTES && !s.contains('\0')),
        "Invalid replacement text"
    );
    let components: Vec<_> = path.split('/').collect();
    let (name, ancestors) = components.split_last().context("Missing file name")?;
    let dir = parent(root, ancestors)?;
    let file = open(&dir, name)?;
    flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    let original = file.metadata()?;
    let identity = fstat(&file)?;
    let bytes = read(&file)?;
    ensure!(
        format!("{:x}", Sha256::digest(&bytes)) == expected_sha256,
        "File changed"
    );
    authorize()?;
    let Some(content) = content else {
        return Ok(());
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let temp = format!(
        ".harness-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let create =
        OFlags::WRONLY | OFlags::CLOEXEC | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW;
    let mut replacement = File::from(openat(
        &dir,
        temp.as_str(),
        create,
        Mode::from_raw_mode(0o600),
    )?);
    let result: Result<()> = (|| {
        let created = replacement.metadata()?;
        ensure!(
            created.uid() == original.uid() && created.gid() == original.gid(),
            "Ownership would change"
        );
        replacement.write_all(content.as_bytes())?;
        replacement.set_permissions(Permissions::from_mode(original.mode() & 0o777))?;
        replacement.sync_all()?;
        authorize()?;
        same_directory(&dir, parent(root, ancestors)?).context("Folder changed")?;
        ensure!(read(&open(&dir, name)?)? == bytes, "File changed");
        unchanged(&dir, name, &identity)?;
        unchanged(&dir, &temp, &fstat(&replacement)?)?;
        renameat(&dir, temp.as_str(), &dir, *name)?;
        Ok(())
    })();
    if result.is_err()
        && let Err(error) = discard(&dir, &temp, &replacement)
    {
        diag!("Workspace temporary file cleanup failed: {error}");
        return result.context("Temporary file cleanup failed");
    }
    result
}
