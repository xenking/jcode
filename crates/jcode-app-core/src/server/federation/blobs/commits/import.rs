use std::{
    ffi::OsString,
    fmt,
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use jcode_federation_types::{
    GitOid, MessageId,
    blob::{CommitRange, MAX_PULL_TIME},
};
use tempfile::{NamedTempFile, TempDir, TempPath};

use super::super::VerifiedBlob;
use super::git::{self, Repository, output_text};

mod reference;
use reference::RefTransaction;

pub(in crate::server) struct ImportTarget {
    repo: Repository,
    range: CommitRange,
}

impl ImportTarget {
    pub(in crate::server) fn open(cwd: &Path, range: CommitRange) -> Result<Self> {
        let repo = Repository::open(cwd)?;
        repo.check_base(range)?;
        reap_stale_quarantine(&repo)?;
        Ok(Self { repo, range })
    }

    pub(in crate::server) fn verify(
        self,
        blob: &VerifiedBlob,
        expired: &dyn Fn() -> bool,
    ) -> Result<VerifiedImport> {
        let quarantine = Quarantine::new(&self.repo, self.range)?;
        let git = || quarantine.command(&self.repo);
        let input = blob.open()?;
        let bytes = input.metadata()?.len();
        let mut index = git();
        index
            .args([
                "index-pack",
                "--stdin",
                "--strict",
                "--no-rev-index",
                "--threads=2",
            ])
            .stdin(input);
        let indexed = git::output_until(index, expired)?;
        let hash: GitOid = output_text(indexed)
            .context("commit pack failed strict Git verification")?
            .strip_prefix("pack\t")
            .context("Git returned no verified pack ID")?
            .parse()?;
        ensure!(
            fs::metadata(quarantine.pack_path(hash).with_extension("pack"))?.len() == bytes,
            "commit pack contains trailing data"
        );
        git::check_range_until(git, self.range, expired)?;
        let head = self.range.head.to_string();
        check_closure_until(git(), &head, expired)?;
        let mut count = git();
        count.args(["rev-list", "--count", &head]);
        if let Some(base) = self.range.base {
            count.arg(format!("^{base}"));
        }
        let commits = output_text(git::output_until(count, expired)?)?.parse()?;
        let already_present = git::status_until(walk(self.repo.closure_command(), &head), expired)?
            .status
            .success();
        let stored_bytes = if already_present {
            None
        } else {
            Some(bytes + fs::metadata(quarantine.pack_path(hash).with_extension("idx"))?.len())
        };
        Ok(VerifiedImport {
            target: self,
            quarantine,
            hash,
            commits,
            stored_bytes,
        })
    }
}

pub(in crate::server) struct VerifiedImport {
    target: ImportTarget,
    quarantine: Quarantine,
    hash: GitOid,
    commits: u64,
    stored_bytes: Option<u64>,
}

pub(in crate::server) enum PublishError {
    Refused(anyhow::Error),
    Unknown(anyhow::Error),
}

impl VerifiedImport {
    pub(in crate::server) fn stored_bytes(&self) -> Option<u64> {
        self.stored_bytes
    }

    pub(in crate::server) fn publish(
        self,
        message: &MessageId,
    ) -> std::result::Result<ImportedCommits, PublishError> {
        let repo = &self.target.repo;
        let range = self.target.range;
        let review = format!("refs/jcode/review/{}", message.as_str());
        let transaction =
            RefTransaction::prepare(repo, self.quarantine.command(repo), &review, range.head)
                .map_err(PublishError::Refused)?;
        let pack = if self.stored_bytes.is_none() {
            None
        } else {
            let pack = self
                .quarantine
                .keep(repo, self.hash)
                .map_err(PublishError::Refused)?;
            // From the first publication onward, never claim a clean refusal on I/O failure.
            let reused_paths = pack.publish().map_err(PublishError::Unknown)?;
            if reused_paths {
                check_closure(repo.closure_command(), &range.head.to_string())
                    .map_err(PublishError::Unknown)?;
            }
            Some(pack)
        };
        transaction.commit().map_err(PublishError::Unknown)?;
        drop(pack);
        Ok(ImportedCommits {
            review,
            range,
            commits: self.commits,
        })
    }
}

pub(in crate::server) struct ImportedCommits {
    review: String,
    range: CommitRange,
    commits: u64,
}

impl fmt::Display for ImportedCommits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[Attached commits: {}, head {}, base ",
            self.review, self.range.head
        )?;
        match self.range.base {
            Some(base) => write!(f, "{base}")?,
            None => f.write_str("none")?,
        }
        write!(f, ", {} commits]", self.commits)
    }
}

struct Quarantine {
    objects: TempDir,
    local_base_store: OsString,
}

const QUARANTINE_PREFIX: &str = "jcode-import-";

/// Remove quarantine directories left by an import that died before its
/// temporary directory could be dropped. A younger directory may belong to a
/// running import, so only directories past the pull deadline plus a margin go.
fn reap_stale_quarantine(repo: &Repository) -> Result<()> {
    let stale_after = MAX_PULL_TIME + Duration::from_secs(60);
    for entry in fs::read_dir(repo.objects())? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(QUARANTINE_PREFIX)
            || !entry.file_type()?.is_dir()
        {
            continue;
        }
        if !entry
            .metadata()?
            .modified()?
            .elapsed()
            .is_ok_and(|age| age >= stale_after)
        {
            continue;
        }
        match fs::remove_dir_all(entry.path()) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

impl Quarantine {
    fn new(repo: &Repository, range: CommitRange) -> Result<Self> {
        let objects = tempfile::Builder::new()
            .prefix(QUARANTINE_PREFIX)
            .tempdir_in(repo.objects())?;
        fs::create_dir(objects.path().join("pack"))?;
        let local_base_store = if range.base.is_some() {
            std::env::join_paths([repo.objects()])?
        } else {
            OsString::new()
        };
        Ok(Self {
            objects,
            local_base_store,
        })
    }

    fn command(&self, repo: &Repository) -> Command {
        let mut git = repo.closure_command();
        git.env("GIT_OBJECT_DIRECTORY", self.objects.path())
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &self.local_base_store);
        git
    }

    fn pack_path(&self, hash: GitOid) -> PathBuf {
        self.objects
            .path()
            .join("pack")
            .join(format!("pack-{hash}"))
    }

    fn keep(&self, repo: &Repository, hash: GitOid) -> Result<KeptPack> {
        let source = self.pack_path(hash);
        let pack_dir = repo.objects().join("pack");
        let destination = pack_dir.join(format!("pack-{hash}"));
        fs::create_dir_all(&pack_dir)?;
        let temp = NamedTempFile::new_in(&pack_dir)?.into_temp_path();
        let keep = destination.with_extension("keep");
        // A keep file pins the verified pack until its ref is durable. Do not
        // take ownership of a keep file already created by a different writer.
        let keep = match temp.persist_noclobber(&keep) {
            Ok(()) => Some(TempPath::from_path(keep)),
            Err(error) if error.error.kind() == ErrorKind::AlreadyExists => None,
            Err(error) => return Err(error.into()),
        };
        Ok(KeptPack {
            source,
            destination,
            _keep: keep,
        })
    }
}

fn walk(mut git: Command, head: &str) -> Command {
    git.args([
        "rev-list",
        "--objects",
        "--no-object-names",
        "--missing=error",
        head,
    ]);
    git
}

fn check_closure(git: Command, head: &str) -> Result<()> {
    output_text(walk(git, head).stdout(Stdio::null()).output()?)
        .context("commit pack has an incomplete object closure")?;
    Ok(())
}

fn check_closure_until(git: Command, head: &str, expired: &dyn Fn() -> bool) -> Result<()> {
    output_text(git::status_until(walk(git, head), expired)?)
        .context("commit pack has an incomplete object closure")?;
    Ok(())
}

struct KeptPack {
    source: PathBuf,
    destination: PathBuf,
    _keep: Option<TempPath>,
}

impl KeptPack {
    fn publish(&self) -> Result<bool> {
        let mut reused_paths = false;
        for ext in ["pack", "idx"] {
            let from = self.source.with_extension(ext);
            let to = self.destination.with_extension(ext);
            File::open(&from)?.sync_all()?;
            match fs::hard_link(from, to) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => reused_paths = true,
                Err(error) => return Err(error.into()),
            }
        }
        #[cfg(unix)]
        if let Some(dir) = self.destination.parent() {
            File::open(dir)?.sync_all()?;
        }
        Ok(reused_paths)
    }
}
