use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use anyhow::{Result, ensure};
use jcode_federation_types::{
    DaemonId, Digest,
    blob::{BlobHash, CHUNK_BYTES, Manifest, PermitId},
};

use super::space::{Reservation, payload_file, private_dir};

/// Only complete, rehashed chunks contribute to the advertised prefix.
pub struct PartialBlob {
    manifest: Manifest,
    lease: Reservation,
    file: File,
    whole: blake3::Hasher,
    prefix: usize,
    written: u64,
    origin: (DaemonId, PermitId, Digest),
}

impl PartialBlob {
    pub(super) fn recover(
        manifest: Manifest,
        lease: Reservation,
        origin: (DaemonId, PermitId, Digest),
    ) -> Result<Self> {
        let mut file = payload_file(&lease.payload())?;
        let on_disk = file.metadata()?.len();
        let mut whole = blake3::Hasher::new();
        let mut buffer = vec![0; CHUNK_BYTES];
        let mut written = 0;
        let mut prefix = 0;
        for expected in &manifest.chunks {
            let len = chunk_len(manifest.bytes - written);
            if written + len as u64 > on_disk {
                break;
            }
            let bytes = &mut buffer[..len];
            file.read_exact(bytes)?;
            if hash(bytes) != *expected {
                break;
            }
            whole.update(bytes);
            written += len as u64;
            prefix += 1;
        }
        if written != on_disk {
            file.set_len(written)?;
        }
        file.seek(SeekFrom::Start(written))?;
        Ok(Self {
            manifest,
            lease,
            file,
            whole,
            prefix,
            written,
            origin,
        })
    }

    pub fn prefix(&self) -> u32 {
        // The manifest is validated before staging and bounds this count.
        self.prefix as u32
    }

    pub fn remaining_bytes(&self) -> u64 {
        self.manifest.bytes - self.written
    }

    pub fn accept(&mut self, chunk: &[u8]) -> Result<()> {
        ensure!(
            chunk.len() == chunk_len(self.remaining_bytes())
                && self.manifest.chunks.get(self.prefix) == Some(&hash(chunk)),
            "blob chunk hash or length mismatch at byte {}",
            self.written
        );
        self.file.write_all(chunk)?;
        self.whole.update(chunk);
        self.written += chunk.len() as u64;
        self.prefix += 1;
        Ok(())
    }

    pub fn verify(self) -> Result<VerifiedBlob> {
        ensure!(self.remaining_bytes() == 0, "blob is incomplete");
        ensure!(
            self.manifest.hash == BlobHash::from_bytes(*self.whole.finalize().as_bytes()),
            "blob whole-object hash mismatch"
        );
        self.file.sync_all()?;
        Ok(VerifiedBlob {
            lease: self.lease,
            origin: self.origin,
        })
    }
}

/// No network or path input can construct this state without verification.
pub struct VerifiedBlob {
    lease: Reservation,
    origin: (DaemonId, PermitId, Digest),
}

impl VerifiedBlob {
    pub(super) fn open(&self) -> Result<File> {
        Ok(File::open(self.lease.payload())?)
    }

    pub(super) fn complete(self) -> Result<()> {
        fs::remove_file(self.lease.payload())?;
        self.lease.remove_empty_entry()
    }

    pub(super) fn read(&self) -> Result<Vec<u8>> {
        Ok(fs::read(self.lease.payload())?)
    }

    pub(super) fn matches(&self, source: DaemonId, permit: PermitId, object: Digest) -> bool {
        self.origin == (source, permit, object)
    }

    /// The inbox names the permanent directory and file, never the peer.
    pub(super) fn register_file(self, path: &Path) -> Result<RegisteredFile> {
        if let Some(parent) = path.parent() {
            private_dir(parent)?;
        }
        fs::hard_link(self.lease.payload(), path)?;
        Ok(RegisteredFile {
            path: path.to_owned(),
            staged: self.lease,
        })
    }
}

pub(super) struct RegisteredFile {
    path: PathBuf,
    staged: Reservation,
}

impl RegisteredFile {
    #[cfg(test)]
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn sync(&self) -> Result<()> {
        #[cfg(unix)]
        if let Some(parent) = self.path.parent() {
            File::open(parent)?.sync_all()?;
        }
        Ok(())
    }

    pub(super) fn complete(self) -> Result<()> {
        fs::remove_file(self.staged.payload())?;
        self.staged.remove_empty_entry()
    }

    pub(super) fn rollback(self) -> Result<()> {
        fs::remove_file(&self.path)?;
        self.sync()?;
        if let Some(parent) = self.path.parent() {
            match fs::remove_dir(parent) {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::DirectoryNotEmpty | std::io::ErrorKind::NotFound
                    ) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
}

pub fn chunk_len(remaining_bytes: u64) -> usize {
    remaining_bytes.min(CHUNK_BYTES as u64) as usize
}

pub(super) fn hash(bytes: &[u8]) -> BlobHash {
    BlobHash::from_bytes(*blake3::hash(bytes).as_bytes())
}
