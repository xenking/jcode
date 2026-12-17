//! Blob streams carry one bounded JSON request and reply, then raw chunks.
//! Both ends know the manifest before opening a pull stream.

use std::{num::NonZeroU32, time::Duration};

use serde::{Deserialize, Serialize};

pub use crate::ids::{BlobHash, PermitId};
use crate::{DaemonId, Digest, FrameError, GitOid};

pub const ALPN: &[u8] = b"jcode/blobs/1";
pub const CHUNK_BYTES: usize = 256 * 1024;
pub const MAX_BYTES: u64 = 1 << 30;
pub const MAX_PULL_TIME: Duration = Duration::from_secs(110);
pub const REPLY_MARGIN: Duration = Duration::from_secs(6);
pub const STREAM_HEADROOM: Duration = Duration::from_secs(6);
pub const GIT_PACK_MEDIA_TYPE: &str = "application/x-git-packed-objects";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitRange {
    pub head: GitOid,
    /// The receiver must already have this commit. No base sends the full closure.
    pub base: Option<GitOid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectKind {
    Attachment,
    GitPack(CommitRange),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub kind: ObjectKind,
    pub media_type: String,
    pub bytes: u64,
    pub hash: BlobHash,
    pub chunks: Vec<BlobHash>,
}

impl Manifest {
    pub fn is_valid(&self) -> bool {
        let token = |part: &str| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&byte))
        };
        self.bytes <= MAX_BYTES
            && self.chunks.len() as u64 == self.bytes.div_ceil(CHUNK_BYTES as u64)
            && self.media_type.len() <= 127
            && self
                .media_type
                .split_once('/')
                .is_some_and(|(kind, subtype)| token(kind) && token(subtype))
    }

    /// Identifies this manifest, not just its contents. A grant cannot be
    /// replayed against a different description of the same bytes.
    pub fn id(&self) -> Result<Digest, FrameError> {
        serde_json::to_vec(self)
            .map(|bytes| Digest::of(&bytes))
            .map_err(FrameError::Json)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// Bytes move from the issuer to the key that presents the grant.
    Pull,
}

/// Persisted by the issuing daemon. No permit fields from a pull request
/// besides the lookup ID are trusted by the issuer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferPermit {
    pub grantee: DaemonId,
    pub object: Digest,
    pub direction: Direction,
    pub byte_ceiling: u64,
    pub expires_unix_secs: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pull {
    pub permit: PermitId,
    pub object: Digest,
    /// Number of contiguous verified chunks already on the receiver's disk.
    pub prefix: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Pull(Pull),
    Ping,
    Limits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    /// Exactly this many raw bytes follow, then the stream finishes.
    Accepted {
        bytes: u64,
    },
    Refused,
    Pong,
    Limits(TransferLimits),
}

/// Rate owned by the sender. This is read on the blob connection and never
/// forms part of the operation payload or its receipt digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferLimits {
    pub direct: bool,
    pub relay_kib_per_sec: NonZeroU32,
}

impl TransferLimits {
    pub fn relay_budget(self, time: Duration) -> u64 {
        let bytes = time.as_millis() * u128::from(self.relay_bytes_per_second()) / 1000;
        bytes.min(u128::from(u64::MAX)) as u64
    }

    pub fn relay_time(self, bytes: usize) -> Duration {
        let nanos = (bytes as u64).saturating_mul(1_000_000_000);
        Duration::from_nanos(nanos.div_ceil(self.relay_bytes_per_second()))
    }

    fn relay_bytes_per_second(self) -> u64 {
        u64::from(self.relay_kib_per_sec.get()) * 1024
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pack_permit_binds_exact_oids_without_changing_file_offers() {
        assert_eq!(
            serde_json::to_string(&ObjectKind::Attachment).unwrap(),
            "\"attachment\""
        );
        let head = "12".repeat(20);
        let base = "34".repeat(20);
        let wire = format!(r#"{{"git_pack":{{"head":"{head}","base":"{base}"}}}}"#);
        let kind: ObjectKind = serde_json::from_str(&wire).unwrap();
        assert_eq!(serde_json::to_string(&kind).unwrap(), wire);
        let mut manifest = Manifest {
            kind,
            media_type: GIT_PACK_MEDIA_TYPE.into(),
            bytes: 32,
            hash: BlobHash::from_bytes([0; 32]),
            chunks: vec![BlobHash::from_bytes([0; 32])],
        };
        let original = manifest.id().unwrap();
        manifest.kind = ObjectKind::GitPack(CommitRange {
            head: head.parse().unwrap(),
            base: None,
        });
        assert_ne!(manifest.id().unwrap(), original);
        assert!(
            serde_json::from_str::<ObjectKind>(&wire.replace(&head, "refs/heads/main")).is_err()
        );
        assert!(serde_json::from_str::<ObjectKind>(&wire.replace(&head, &head[..12])).is_err());
    }
}
