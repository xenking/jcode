//! Blob streams carry one bounded JSON request and reply, then raw chunks.
//! Both ends know the manifest before opening a pull stream.

use serde::{Deserialize, Serialize};

pub use crate::ids::{BlobHash, PermitId};
use crate::{DaemonId, Digest, FrameError};

pub const ALPN: &[u8] = b"jcode/blobs/1";
pub const CHUNK_BYTES: usize = 256 * 1024;
pub const MAX_BYTES: u64 = 1 << 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectKind {
    Attachment,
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
}
