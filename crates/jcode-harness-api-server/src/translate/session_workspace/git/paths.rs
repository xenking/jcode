use super::super::access::{same_directory, subdir, text};
use anyhow::{Context, Result, ensure};
use rustix::fs::{AtFlags, Dir, FileType, Stat, fstat, statat};
use std::{fs::File, path::Path};

const MAX_BYTES: i64 = 8 * 1024 * 1024;

pub(super) fn private(path: &str) -> bool {
    // Application auth modules and tokenizer implementations are common in
    // source trees. Never generalize the exception to keys or config files.
    let source = path
        .split('/')
        .any(|part| matches!(part, "src" | "lib" | "test" | "tests"))
        && matches!(
            Path::new(path).extension().and_then(|ext| ext.to_str()),
            Some(
                "rs" | "ts"
                    | "tsx"
                    | "js"
                    | "jsx"
                    | "kt"
                    | "py"
                    | "go"
                    | "java"
                    | "swift"
                    | "cpp"
                    | "c"
                    | "h"
            )
        );
    path.split('/').any(|part| {
        let name = part.to_ascii_lowercase();
        matches!(
            name.as_str(),
            ".jcode"
                | ".config"
                | ".local"
                | ".ssh"
                | ".aws"
                | ".azure"
                | ".gnupg"
                | ".kube"
                | ".docker"
                | "config.toml"
                | "auth.json"
                | "accounts.json"
                | ".netrc"
                | ".npmrc"
                | ".pypirc"
                | ".env"
                | "id_rsa"
                | "id_ed25519"
                | "id_ecdsa"
                | "id_dsa"
                | "shadow"
                | "gshadow"
                | "master.passwd"
        ) || (!source && matches!(name.as_str(), "auth" | "accounts"))
            || name.starts_with(".env.")
            || [".env", ".pem", ".key", ".p12", ".pfx"]
                .iter()
                .any(|suffix| name.ends_with(*suffix))
            || (name.contains("token") && !(source && name.starts_with("tokeniz")))
            || ["credential", "secret"]
                .iter()
                .any(|word| name.contains(*word))
    })
}

pub(super) fn info_file(git: &File, name: &str) -> Result<Option<String>> {
    fn present(dir: &File, name: &str) -> Result<bool> {
        match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(info) => {
                owned(&info)?;
                Ok(true)
            }
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
    if !present(git, "info")? {
        return Ok(None);
    }
    let info = subdir(git, Path::new("info"))?;
    present(&info, name)?
        .then(|| text(&info, Path::new(name), 64 * 1024))
        .transpose()
}

fn owned(info: &Stat) -> Result<FileType> {
    ensure!(
        info.st_uid == rustix::process::geteuid().as_raw() && info.st_mode & 0o022 == 0,
        "Checkout entry is not private to its owner"
    );
    let kind = FileType::from_raw_mode(info.st_mode);
    ensure!(
        kind == FileType::Directory || kind == FileType::RegularFile && info.st_nlink == 1,
        "Unsupported checkout entry"
    );
    Ok(kind)
}

fn objects(dir: &File, depth: u8, remaining: &mut usize) -> Result<()> {
    ensure!(depth <= 2, "Unsupported object store");
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        *remaining = remaining.checked_sub(1).context("Object store too large")?;
        let leaf = name.to_str()?;
        ensure!(
            !matches!(leaf, "alternates" | "http-alternates") && !leaf.ends_with(".promisor"),
            "Object store depends on alternate sources"
        );
        let info = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if owned(&info)? == FileType::Directory {
            objects(&subdir(dir, Path::new(leaf))?, depth + 1, remaining)?;
        }
    }
    Ok(())
}

pub(super) fn checkout(root: &File, git: &File, pinned: &File) -> Result<()> {
    for dir in [root, git, pinned] {
        ensure!(
            owned(&fstat(dir)?)? == FileType::Directory,
            "Expected checkout directory"
        );
    }
    same_directory(pinned, subdir(git, Path::new("objects"))?)?;
    let index = statat(git, "index", AtFlags::SYMLINK_NOFOLLOW)?;
    ensure!(
        owned(&index)? == FileType::RegularFile && (12..=MAX_BYTES).contains(&index.st_size),
        "Unsupported Git index"
    );
    let mut remaining = 20_000;
    objects(pinned, 0, &mut remaining)
}

pub(super) fn changed(root: &File, path: &str, status: &str) -> Result<()> {
    let mut dir = root.try_clone()?;
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        let info = match statat(&dir, part, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(info) => info,
            Err(rustix::io::Errno::NOENT) if status.contains('D') => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let kind = owned(&info)?;
        if parts.peek().is_none() {
            ensure!(
                kind == FileType::RegularFile && info.st_size <= MAX_BYTES,
                "Expected a bounded file"
            );
        } else {
            ensure!(kind == FileType::Directory, "Expected a local folder");
            dir = subdir(&dir, Path::new(part))?;
        }
    }
    Ok(())
}
