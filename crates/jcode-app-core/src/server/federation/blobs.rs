pub(super) mod dm;
mod space;
mod staging;

#[cfg(test)]
mod tests;

use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use jcode_federation_types::{
    AttachmentOffer, DaemonId, MessageId, SessionKey,
    blob::{
        BlobHash, CHUNK_BYTES, Direction, MAX_BYTES, Manifest, ObjectKind, PermitId, Pull,
        TransferPermit,
    },
};

use space::{RETENTION, Space, payload_file};
pub use staging::{PartialBlob, VerifiedBlob, chunk_len};

pub struct BlobStore {
    incoming: Arc<Space>,
    outgoing: Arc<Space>,
    registered: PathBuf,
}

impl BlobStore {
    pub(super) fn open(root: &Path) -> Result<Self> {
        Ok(Self {
            incoming: Space::open(root.join("partial"))?,
            outgoing: Space::open(root.join("offers"))?,
            registered: root.join("registered"),
        })
    }

    pub(super) fn reap(&self) -> Result<()> {
        self.incoming.reap()?;
        self.outgoing.reap()?;
        Ok(())
    }

    fn register_dm_attachment(
        &self,
        session: &SessionKey,
        message: &MessageId,
        index: usize,
        offer: &AttachmentOffer,
        blob: VerifiedBlob,
    ) -> Result<staging::RegisteredFile> {
        let path = self
            .registered
            .join(session.as_str())
            .join(message.as_str())
            .join(format!("{index}-{}-{}", offer.manifest.hash, offer.name));
        blob.register_file(&path)
    }

    /// Seal local input before issuing a grant. The listener never reopens
    /// the original path, and grants outlive a daemon restart.
    pub(super) fn offer(
        &self,
        peer: DaemonId,
        kind: ObjectKind,
        media_type: String,
        bytes: u64,
        mut input: impl Read,
    ) -> Result<(PermitId, Manifest)> {
        ensure!(bytes <= MAX_BYTES, "blob is too large");
        let id = PermitId::from_bytes(uuid::Uuid::new_v4().into_bytes());
        let lease = self
            .outgoing
            .reserve(self.outgoing.entry(id.to_string()), bytes)?;
        let mut file = payload_file(&lease.payload())?;
        let mut whole = blake3::Hasher::new();
        let mut chunks = Vec::new();
        let mut data = vec![0; CHUNK_BYTES];
        let mut remaining = bytes;
        while remaining > 0 {
            let chunk = &mut data[..chunk_len(remaining)];
            input.read_exact(chunk)?;
            file.write_all(chunk)?;
            chunks.push(staging::hash(chunk));
            whole.update(chunk);
            remaining -= chunk.len() as u64;
        }
        ensure!(
            input.read(&mut data[..1])? == 0,
            "blob source grew while sealing"
        );
        file.sync_all()?;
        let manifest = Manifest {
            kind,
            media_type,
            bytes,
            hash: BlobHash::from_bytes(*whole.finalize().as_bytes()),
            chunks,
        };
        ensure!(manifest.is_valid(), "invalid blob manifest");
        let permit = TransferPermit {
            grantee: peer,
            object: manifest.id()?,
            direction: Direction::Pull,
            byte_ceiling: bytes,
            expires_unix_secs: unix_secs()? + RETENTION.as_secs(),
        };
        crate::storage::write_text_secret(&lease.permit(), &serde_json::to_string(&permit)?)?;
        Ok((id, manifest))
    }

    pub fn open_pull(&self, peer: DaemonId, pull: Pull) -> Result<OpenBlob> {
        self.open_pull_at(peer, pull, unix_secs()?)
    }

    fn open_pull_at(&self, peer: DaemonId, pull: Pull, now: u64) -> Result<OpenBlob> {
        let dir = self.outgoing.entry(pull.permit.to_string());
        let permit: TransferPermit = serde_json::from_slice(&fs::read(dir.join("permit.json"))?)?;
        let size = permit.byte_ceiling;
        ensure!(
            permit.grantee == peer
                && permit.object == pull.object
                && permit.direction == Direction::Pull
                && permit.expires_unix_secs > now
                && size <= MAX_BYTES,
            "blob permit does not authorize this pull"
        );
        ensure!(
            u64::from(pull.prefix) <= size.div_ceil(CHUNK_BYTES as u64),
            "invalid blob prefix"
        );
        let lease = self.outgoing.pin(dir, size)?;
        let mut file = File::open(lease.payload())?;
        ensure!(
            file.metadata()?.len() == size,
            "sealed blob size differs from permit"
        );
        let offset = (u64::from(pull.prefix) * CHUNK_BYTES as u64).min(size);
        file.seek(SeekFrom::Start(offset))?;
        Ok(OpenBlob {
            file: tokio::fs::File::from_std(file),
            bytes: size - offset,
            _lease: lease,
        })
    }

    pub fn stage(
        &self,
        source: DaemonId,
        permit: PermitId,
        manifest: Manifest,
    ) -> Result<PartialBlob> {
        ensure!(manifest.is_valid(), "invalid blob manifest");
        let object = manifest.id()?;
        let dir = self.incoming.entry(format!("{source}-{permit}-{object}"));
        let lease = self.incoming.reserve(dir, manifest.bytes)?;
        PartialBlob::recover(manifest, lease, (source, permit, object))
    }
}

pub struct OpenBlob {
    file: tokio::fs::File,
    bytes: u64,
    _lease: space::Reservation,
}

impl OpenBlob {
    pub fn remaining_bytes(&self) -> u64 {
        self.bytes
    }

    pub async fn read_chunk(&mut self, buffer: &mut [u8]) -> Result<usize> {
        use tokio::io::AsyncReadExt;
        let len = chunk_len(self.bytes).min(buffer.len());
        self.file.read_exact(&mut buffer[..len]).await?;
        self.bytes -= len as u64;
        Ok(len)
    }
}

fn unix_secs() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("invalid system clock")?
        .as_secs())
}
