//! One-use comparison for the isolated synthetic provider verifier.
//!
//! The control is never persisted or sent. The provider can measure its size
//! through its normal serializer only if the exact projected prefix survived
//! request preparation. Any ambiguity leaves the comparison unavailable.

use super::Message;
use sha2::{Digest, Sha256};
use std::sync::Mutex;

/// Observation is optional. Report the failed operation, never the payload,
/// OS error details, path or untrusted values from the provider.
pub fn observed<T, E>(operation: &'static str, result: Result<T, E>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(_) => {
            crate::logging::debug(&format!(
                "Synthetic context observation failed during {operation}"
            ));
            None
        }
    }
}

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
        || home.parent()?
            != observed(
                "resolve temporary directory",
                Path::new("/tmp").canonicalize(),
            )?
        || observed("resolve test home", home.canonicalize())? != home
        || observed("inspect home", home.metadata())?
            .permissions()
            .mode()
            & 0o777
            != 0o700
    {
        return None;
    }
    let path = home.join("native-proof.json");
    let metadata = observed("inspect sentinel", path.symlink_metadata())?;
    if !metadata.is_file()
        || metadata.len() > 4096
        || metadata.permissions().mode() & 0o777 != 0o600
    {
        return None;
    }
    let bytes = observed("open sentinel", std::fs::read(path))?;
    let config: serde_json::Value = observed("parse sentinel", serde_json::from_slice(&bytes))?;
    let key = observed(
        "validate sentinel key",
        uuid::Uuid::parse_str(config["key"].as_str()?),
    )?;
    (key.get_version_num() == 4).then_some(key)
}

#[cfg(not(unix))]
fn fixture_key() -> Option<uuid::Uuid> {
    None
}

/// Measure the candidates at a real boundary without adding a tool call,
/// instruction or reminder to an autonomous trial.
pub fn observe_offers(
    manager: &super::CompactionManager,
    session: &crate::session::Session,
    cold: bool,
) {
    if fixture_key().is_none() || session.message_count() > MAX_MESSAGES {
        return;
    }
    if let Err(error) = append_offers(manager, session, cold) {
        crate::logging::warn(&format!(
            "Synthetic context observation unavailable: {}",
            error.kind()
        ));
    }
}

fn append_offers(
    manager: &super::CompactionManager,
    session: &crate::session::Session,
    cold: bool,
) -> std::io::Result<()> {
    use serde_json::json;
    use std::fs::OpenOptions;
    use std::io::{ErrorKind, Write};

    let Some(home) = jcode_env::var_os("JCODE_HOME") else {
        return Ok(());
    };
    let path = std::path::PathBuf::from(home).join("native-offers.jsonl");
    let digest = |text: &str| hex::encode(Sha256::digest(text.as_bytes()));
    let mut groups = 0;
    for row in session.iter_messages() {
        for block in row.content.iter() {
            if let super::ContentBlock::ToolResult {
                content,
                tool_use_id,
                ..
            } = block
                && tool_use_id.starts_with("call_synthetic_group_")
                && content.contains("JCODE_PROOF_")
            {
                groups += 1;
            }
        }
    }
    if groups < 3 {
        return Ok(());
    }
    let candidates: Vec<_> = manager
        .native_context_offers(session)
        .into_iter()
        .map(|offer| {
            let sources: Vec<_> = offer
                .sources
                .iter()
                .skip(1)
                .step_by(2)
                .filter_map(|source| {
                    let index = super::native_context::resolve_event(session, source)?;
                    let row = session.message_at(index)?;
                    let [
                        super::ContentBlock::ToolResult {
                            content,
                            tool_use_id,
                            ..
                        },
                    ] = row.content.as_ref()
                    else {
                        return None;
                    };
                    (tool_use_id.starts_with("call_synthetic_group_")
                        && content.contains("JCODE_PROOF_"))
                    .then(|| json!({"source":digest(source), "digest":digest(content)}))
                })
                .collect();
            json!({"candidate":digest(&offer.candidate), "sources":sources})
        })
        .collect();
    let record = json!({"session":digest(session.id()), "cold":cold, "groups":groups, "candidates":candidates,
        "projected":manager.has_native_context_projection()});
    let mut bytes = serde_json::to_vec(&record)?;
    bytes.push(b'\n');
    let mut options = OpenOptions::new();
    options.append(true);
    if let Ok(metadata) = path.symlink_metadata() {
        if !metadata.is_file() || metadata.len() > 256 * 1024 {
            return Err(ErrorKind::InvalidInput.into());
        }
    } else {
        options.create_new(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(&bytes)
}

fn fingerprint(messages: &[Message]) -> Option<[u8; 32]> {
    let bytes = observed("serialize control messages", serde_json::to_vec(messages))?;
    (bytes.len() <= MAX_BYTES).then(|| Sha256::digest(bytes).into())
}

pub(super) fn before(messages: &[Message]) -> Option<Control> {
    let key = fixture_key()?;
    if messages.len() > MAX_MESSAGES {
        return None;
    }
    let bytes = observed("serialize control messages", serde_json::to_vec(messages))?;
    if bytes.len() > MAX_BYTES
        || !observed("validate control encoding", std::str::from_utf8(&bytes))?
            .contains("JCODE_PROOF_")
    {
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

    fn prepared(mut self, projected: &[Message], timestamps: bool) -> Option<Bound> {
        // The real send path stamps both user and tool result blocks after
        // projection. Preserve exact equality rather than stripping prefixes.
        if timestamps {
            self.original = Message::with_timestamps(&self.original);
            self.paired(&Message::with_timestamps(projected))
        } else {
            self.paired(projected)
        }
    }

    pub(super) fn bind(self, projected: &[Message]) {
        let timestamps = crate::config::config().features.message_timestamps;
        if let Ok(mut slot) = PENDING.lock() {
            *slot = self.prepared(projected, timestamps);
        }
    }
}

impl Bound {
    fn matches(&self, key: uuid::Uuid, messages: &[Message]) -> bool {
        key == self.control.key
            && messages.len() <= MAX_MESSAGES
            && messages.get(..self.len).and_then(fingerprint) == Some(self.digest)
    }

    fn consume(self, key: uuid::Uuid, messages: &[Message]) -> Option<Vec<Message>> {
        if !self.matches(key, messages) {
            return None;
        }
        let mut control = self.control.original;
        control.extend_from_slice(&messages[self.len..]);
        Some(control)
    }
}

/// Observe a match in an isolated loopback preflight without consuming the
/// one-shot control. This marker cannot be used as evidence of a live request.
pub fn verify_preflight(messages: &[Message]) {
    if jcode_env::var_os("JCODE_NATIVE_PROOF_PREFLIGHT").as_deref()
        != Some(std::ffi::OsStr::new("1"))
    {
        return;
    }
    let Some(key) = fixture_key() else { return };
    let Some(home) = jcode_env::var_os("JCODE_HOME") else {
        return;
    };
    let paired = PENDING.lock().is_ok_and(|slot| {
        slot.as_ref()
            .is_some_and(|bound| bound.matches(key, messages))
    });
    if paired {
        let path = std::path::PathBuf::from(home).join("matched-control");
        let mut options = std::fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        if let Err(error) = options.write(true).create_new(true).open(path)
            && error.kind() != std::io::ErrorKind::AlreadyExists
        {
            crate::logging::debug("Could not mark the synthetic control preflight");
        }
    }
}

/// Serializer-only counterfactual. Never feed this to a transport.
pub fn control_for(messages: &[Message]) -> Option<Vec<Message>> {
    let key = fixture_key()?;
    let pair = observed("lock pending control", PENDING.lock())?.take()?;
    pair.consume(key, messages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_proof_stamps_both_histories_and_refuses_mismatched_prefixes() {
        let key = uuid::Uuid::new_v4();
        let full = vec![Message::user("early"), Message::user("retained")];
        let trimmed = &full[1..];
        let bind = |timestamps| {
            Control {
                key,
                original: full.clone(),
            }
            .prepared(trimmed, timestamps)
            .unwrap()
        };
        let stamped = Message::with_timestamps(trimmed);
        assert!(bind(true).consume(key, trimmed).is_none());
        assert!(bind(false).consume(key, &stamped).is_none());
        assert!(
            bind(true)
                .consume(key, &[Message::user("changed")])
                .is_none()
        );
        let mut outbound = stamped;
        outbound.push(Message::user("request-only epilogue"));
        let mut expected = Message::with_timestamps(&full);
        expected.push(outbound[1].clone());
        assert_eq!(
            fingerprint(&bind(true).consume(key, &outbound).unwrap()),
            fingerprint(&expected)
        );
    }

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
