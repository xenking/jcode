//! Identifiers that cross the wire. Each parses at the boundary, so a value of
//! one of these types is always valid.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

/// A daemon's stable identity: its iroh endpoint public key, persisted under
/// `$JCODE_HOME/iroh`. Not the per-start server identity a daemon mints for
/// local clients. Written as 64 lowercase hex digits, the same text as the
/// iroh endpoint ID.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DaemonId([u8; 32]);

impl DaemonId {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// One seat of a swarm that spans daemons. The coordinator's daemon mints it,
/// and every later operation on the seat names it: budget, roster, governance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SeatId(pub OpId);

/// One command from one sender. The sender keeps it across retries, so the
/// receiver can tell a retry from a new command.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct OpId([u8; 16]);

impl OpId {
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }
}

/// A SHA-256 digest, here of a command's canonical payload.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Digest([u8; 32]);

impl Digest {
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub(crate) fn of(bytes: &[u8]) -> Self {
        use sha2::Digest as _;
        Self(sha2::Sha256::digest(bytes).into())
    }
}

/// A BLAKE3 digest of attachment bytes, distinct from a wire payload digest.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct BlobHash([u8; 32]);

impl BlobHash {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

/// An opaque grant ID. Knowing the ID is not enough without the grantee key.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PermitId([u8; 16]);

impl PermitId {
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }
}

/// A session ID on the daemon that owns the session. Restricted to the
/// characters a daemon accepts in a file name, so a receiver may use it in a
/// path once parsed.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SessionKey(String);

impl SessionKey {
    const MAX_LEN: usize = 128;

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The receiver's name for an accepted message. It is derived from the sender
/// and the operation, so a retried command always names the same message.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct MessageId(String);

impl MessageId {
    const PREFIX: &str = "fdm_";

    pub fn derive(sender: DaemonId, op: OpId) -> Self {
        let mut bytes = Vec::with_capacity(48);
        bytes.extend_from_slice(sender.as_bytes());
        bytes.extend_from_slice(&op.0);
        let digest = Digest::of(&bytes);
        Self(format!("{}{}", Self::PREFIX, hex(&digest.0[..16])))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why a wire identifier failed to parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidId(&'static str);

impl fmt::Display for InvalidId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for InvalidId {}

/// An exact Git object ID, never a revision expression or an abbreviation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum GitOid {
    Sha1([u8; 20]),
    Sha256([u8; 32]),
}

impl GitOid {
    pub fn format(self) -> &'static str {
        match self {
            Self::Sha1(_) => "sha1",
            Self::Sha256(_) => "sha256",
        }
    }
}

impl FromStr for GitOid {
    type Err = InvalidId;

    fn from_str(text: &str) -> Result<Self, InvalidId> {
        let error = "Git object ID must be 40 or 64 lowercase hex digits";
        match text.len() {
            40 => unhex(text, error).map(Self::Sha1),
            64 => unhex(text, error).map(Self::Sha256),
            _ => Err(InvalidId(error)),
        }
    }
}

impl fmt::Display for GitOid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes: &[u8] = match self {
            Self::Sha1(bytes) => bytes,
            Self::Sha256(bytes) => bytes,
        };
        f.write_str(&hex(bytes))
    }
}

impl TryFrom<String> for GitOid {
    type Error = InvalidId;

    fn try_from(text: String) -> Result<Self, InvalidId> {
        text.parse()
    }
}

impl From<GitOid> for String {
    fn from(oid: GitOid) -> Self {
        oid.to_string()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex<const N: usize>(text: &str, what: &'static str) -> Result<[u8; N], InvalidId> {
    let digits = text.as_bytes();
    if digits.len() != N * 2 {
        return Err(InvalidId(what));
    }
    let nibble = |digit: u8| match digit {
        b'0'..=b'9' => Ok(digit - b'0'),
        b'a'..=b'f' => Ok(digit - b'a' + 10),
        _ => Err(InvalidId(what)),
    };
    let mut out = [0; N];
    for (byte, [high, low]) in out.iter_mut().zip(digits.as_chunks::<2>().0) {
        *byte = nibble(*high)? << 4 | nibble(*low)?;
    }
    Ok(out)
}

fn is_key(text: &str, max: usize) -> bool {
    !text.is_empty()
        && text.len() <= max
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

macro_rules! hex_id {
    ($type:ident, $len:literal, $what:literal) => {
        impl FromStr for $type {
            type Err = InvalidId;
            fn from_str(text: &str) -> Result<Self, InvalidId> {
                unhex::<$len>(text, $what).map(Self)
            }
        }
        impl fmt::Display for $type {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&hex(&self.0))
            }
        }
        impl fmt::Debug for $type {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({self})", stringify!($type))
            }
        }
        impl TryFrom<String> for $type {
            type Error = InvalidId;
            fn try_from(text: String) -> Result<Self, InvalidId> {
                text.parse()
            }
        }
        impl From<$type> for String {
            fn from(id: $type) -> String {
                id.to_string()
            }
        }
    };
}

hex_id!(DaemonId, 32, "daemon ID must be 64 lowercase hex digits");
hex_id!(OpId, 16, "operation ID must be 32 lowercase hex digits");
hex_id!(Digest, 32, "digest must be 64 lowercase hex digits");
hex_id!(BlobHash, 32, "blob hash must be 64 lowercase hex digits");
hex_id!(PermitId, 16, "permit ID must be 32 lowercase hex digits");

macro_rules! key_id {
    ($type:ident, $check:expr, $what:literal) => {
        impl FromStr for $type {
            type Err = InvalidId;
            fn from_str(text: &str) -> Result<Self, InvalidId> {
                let check: fn(&str) -> bool = $check;
                if check(text) {
                    Ok(Self(text.to_owned()))
                } else {
                    Err(InvalidId($what))
                }
            }
        }
        impl fmt::Display for $type {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl fmt::Debug for $type {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({})", stringify!($type), self.0)
            }
        }
        impl TryFrom<String> for $type {
            type Error = InvalidId;
            fn try_from(text: String) -> Result<Self, InvalidId> {
                text.parse()
            }
        }
        impl From<$type> for String {
            fn from(id: $type) -> String {
                id.0
            }
        }
    };
}

key_id!(
    SessionKey,
    |text| is_key(text, SessionKey::MAX_LEN),
    "session ID must be 1 to 128 ASCII letters, digits, `_` or `-`"
);
key_id!(
    MessageId,
    |text| text
        .strip_prefix(MessageId::PREFIX)
        .is_some_and(|rest| unhex::<16>(rest, "").is_ok()),
    "message ID must be `fdm_` and 32 lowercase hex digits"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip_through_their_text() {
        let daemon = DaemonId::from_bytes([0xab; 32]);
        assert_eq!(daemon.to_string(), "ab".repeat(32));
        assert_eq!(daemon.to_string().parse::<DaemonId>().unwrap(), daemon);
        let op = OpId::from_bytes([7; 16]);
        assert_eq!(
            serde_json::to_string(&op).unwrap(),
            format!("\"{}\"", "07".repeat(16))
        );
        let message = MessageId::derive(daemon, op);
        assert_eq!(message.as_str().parse::<MessageId>().unwrap(), message);
        assert_eq!(MessageId::derive(daemon, op), message);
        assert_ne!(
            MessageId::derive(daemon, OpId::from_bytes([8; 16])),
            message
        );
    }

    #[test]
    fn malformed_ids_do_not_parse() {
        assert!("AB".repeat(32).parse::<DaemonId>().is_err());
        assert!("ab".repeat(31).parse::<DaemonId>().is_err());
        assert!("../etc".parse::<SessionKey>().is_err());
        assert!("".parse::<SessionKey>().is_err());
        assert!("session_fox_1".parse::<SessionKey>().is_ok());
        assert!(serde_json::from_str::<SessionKey>("\"a/b\"").is_err());
        assert!("fdm_xyz".parse::<MessageId>().is_err());
    }
}
