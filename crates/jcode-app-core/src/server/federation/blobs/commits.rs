//! Seal commits into the existing blob store and import them without a checkout.

mod git;
mod import;

use std::{
    fs::File,
    io::{self, Read, Seek, Write},
    path::Path,
    process::Stdio,
};

use anyhow::{Context, Result};
use jcode_federation_types::{
    AttachmentOffer, DaemonId,
    blob::{CommitRange, GIT_PACK_MEDIA_TYPE, MAX_BYTES, ObjectKind},
};

use super::BlobStore;
use git::Repository;
pub(in crate::server) use import::{ImportTarget, PublishError, VerifiedImport};

pub(in crate::server) fn resolve(
    cwd: &Path,
    head: &str,
    base: Option<&str>,
) -> Result<CommitRange> {
    let repo = Repository::open(cwd)?;
    Ok(CommitRange {
        head: repo.resolve(head)?,
        base: base.map(|rev| repo.resolve(rev)).transpose()?,
    })
}

/// Used for a DM, a worker's initial workspace, or its committed result.
pub(in crate::server) fn offer(
    store: &BlobStore,
    peer: DaemonId,
    cwd: &Path,
    range: CommitRange,
) -> Result<AttachmentOffer> {
    let repo = Repository::open(cwd)?;
    repo.check_format(range)?;
    git::check_range(|| repo.command(), range)?;
    let pack = pack(&repo, range)?;
    let (permit, manifest) = store.offer(
        peer,
        ObjectKind::GitPack(range),
        GIT_PACK_MEDIA_TYPE.into(),
        pack.metadata()?.len(),
        pack,
    )?;
    Ok(AttachmentOffer {
        name: "commits".into(),
        permit,
        manifest,
    })
}

fn pack(repo: &Repository, range: CommitRange) -> Result<File> {
    let mut pack = tempfile::tempfile()?;
    let mut revisions = tempfile::tempfile()?;
    writeln!(revisions, "{}", range.head)?;
    if let Some(base) = range.base {
        writeln!(revisions, "^{base}")?;
    }
    revisions.rewind()?;
    let mut errors = tempfile::tempfile()?;
    let mut child = repo
        .command()
        .args(["pack-objects", "--stdout", "--revs"])
        .stdin(revisions)
        .stderr(errors.try_clone()?)
        .stdout(Stdio::piped())
        .spawn()
        .context("start git pack-objects")?;
    let Some(stdout) = child.stdout.take() else {
        git::stop_child(&mut child);
        anyhow::bail!("git pack-objects did not expose piped stdout");
    };
    let copied = io::copy(&mut stdout.take(MAX_BYTES + 1), &mut pack);
    if !matches!(copied, Ok(bytes) if bytes <= MAX_BYTES) {
        git::stop_child(&mut child);
        copied.context("could not spool commit pack")?;
        anyhow::bail!("commit pack exceeds {MAX_BYTES} bytes; send a smaller range");
    }
    let status = child.wait()?;
    errors.rewind()?;
    if !status.success() {
        let mut detail = Vec::new();
        errors.take(8192).read_to_end(&mut detail)?;
        anyhow::bail!(
            "git pack-objects failed: {}",
            String::from_utf8_lossy(&detail).trim()
        );
    }
    pack.rewind()?;
    Ok(pack)
}
