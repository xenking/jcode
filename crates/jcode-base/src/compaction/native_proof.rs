//! One-use comparison for the isolated synthetic provider verifier.
//!
//! The control is never persisted or sent. The provider can measure its size
//! through its normal serializer only if the exact projected prefix survived
//! request preparation. Any ambiguity leaves the comparison unavailable.

use super::Message;
use sha2::{Digest, Sha256};
use std::sync::Mutex;

const MAX_MESSAGES: usize = 512;
const MAX_BYTES: usize = 2 * 1024 * 1024;

pub(super) struct Control {
    key: uuid::Uuid,
    original: Vec<Message>,
}

struct Bound {
    control: Control,
    len: usize,
    digest: [u8; 32],
}

// The fixture runs one synthetic session per private process. Another
// projection replaces the pending one and mismatches fail closed.
static PENDING: Mutex<Option<Bound>> = Mutex::new(None);

#[cfg(unix)]
fn fixture_key() -> Option<uuid::Uuid> {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    if jcode_env::var_os("JCODE_NATIVE_PROOF").as_deref()? != "1" {
        return None;
    }
    let home = PathBuf::from(jcode_env::var_os("JCODE_HOME")?);
    if !home
        .file_name()?
        .to_str()?
        .starts_with("jcode-native-proof-")
        || home.parent()? != Path::new("/tmp").canonicalize().ok()?
        || home.canonicalize().ok()? != home
        || home.metadata().ok()?.permissions().mode() & 0o777 != 0o700
    {
        return None;
    }
    let path = home.join("native-proof.json");
    let metadata = path.symlink_metadata().ok()?;
    if !metadata.is_file()
        || metadata.len() > 4096
        || metadata.permissions().mode() & 0o777 != 0o600
    {
        return None;
    }
    let config: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let key = uuid::Uuid::parse_str(config["key"].as_str()?).ok()?;
    (key.get_version_num() == 4).then_some(key)
}

#[cfg(not(unix))]
fn fixture_key() -> Option<uuid::Uuid> {
    None
}

fn fingerprint(messages: &[Message]) -> Option<[u8; 32]> {
    let bytes = serde_json::to_vec(messages).ok()?;
    (bytes.len() <= MAX_BYTES).then(|| Sha256::digest(bytes).into())
}

pub(super) fn before(messages: &[Message]) -> Option<Control> {
    let key = fixture_key()?;
    if messages.len() > MAX_MESSAGES {
        return None;
    }
    let bytes = serde_json::to_vec(messages).ok()?;
    if bytes.len() > MAX_BYTES || !std::str::from_utf8(&bytes).ok()?.contains("JCODE_PROOF_") {
        return None;
    }
    Some(Control {
        key,
        original: messages.to_vec(),
    })
}

impl Control {
    fn paired(self, projected: &[Message]) -> Option<Bound> {
        if projected.is_empty() || projected.len() >= self.original.len() {
            return None;
        }
        Some(Bound {
            control: self,
            len: projected.len(),
            digest: fingerprint(projected)?,
        })
    }

    pub(super) fn bind(self, projected: &[Message]) {
        if let Ok(mut slot) = PENDING.lock() {
            *slot = self.paired(projected);
        }
    }
}

impl Bound {
    fn consume(self, key: uuid::Uuid, messages: &[Message]) -> Option<Vec<Message>> {
        if key != self.control.key
            || messages.len() > MAX_MESSAGES
            || self.digest != fingerprint(messages.get(..self.len)?)?
        {
            return None;
        }
        let mut control = self.control.original;
        control.extend_from_slice(&messages[self.len..]);
        Some(control)
    }
}

/// Serializer-only counterfactual. Never feed this to a transport.
pub fn control_for(messages: &[Message]) -> Option<Vec<Message>> {
    let key = fixture_key()?;
    let pair = PENDING.lock().ok()?.take()?;
    pair.consume(key, messages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_context_proof_is_bound_to_the_exact_prefix_and_fixture() {
        let key = uuid::Uuid::new_v4();
        let a = Message::user("source");
        let b = Message::user("retained");
        let c = Message::user("request reminder");
        let make = || {
            Control {
                key,
                original: vec![a.clone(), b.clone()],
            }
            .paired(std::slice::from_ref(&b))
            .expect("smaller projection")
        };
        assert!(
            make()
                .consume(uuid::Uuid::new_v4(), std::slice::from_ref(&b))
                .is_none()
        );
        assert!(make().consume(key, std::slice::from_ref(&a)).is_none());
        assert!(make().consume(key, &[]).is_none());
        let control = make().consume(key, &[b.clone(), c.clone()]).expect("match");
        assert_eq!(fingerprint(&control), fingerprint(&[a, b, c]));
    }
}
