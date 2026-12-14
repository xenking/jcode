use crate::session::{ContentBlock, StoredMessage};
use crate::storage;
use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

const BLOB_PREFIX: &str = "jcode-blob:sha256:";
const UNAVAILABLE_PREFIX: &str = "\n[Session image unavailable: ";

pub(in crate::session) fn is_unavailable_placeholder(text: &str) -> bool {
    text.starts_with(UNAVAILABLE_PREFIX)
}

pub(in crate::session) fn is_reference(data: &str) -> bool {
    data.starts_with(BLOB_PREFIX)
}

fn blob_path(digest: &str) -> Result<PathBuf> {
    anyhow::ensure!(
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid session image blob digest"
    );
    Ok(storage::jcode_dir()?
        .join("session-image-blobs")
        .join(digest))
}

pub(in crate::session) fn resolve(data: &str) -> Result<String> {
    match data.strip_prefix(BLOB_PREFIX) {
        Some(digest) => {
            let path = blob_path(digest)?;
            let data = std::fs::read_to_string(&path)
                .with_context(|| format!("cannot read session image blob {}", path.display()))?;
            let bytes = STANDARD.decode(&data).with_context(|| {
                format!("invalid base64 in session image blob {}", path.display())
            })?;
            anyhow::ensure!(
                !bytes.is_empty() && format!("{:x}", Sha256::digest(&bytes)) == digest,
                "empty or corrupt session image blob {}",
                path.display()
            );
            Ok(data)
        }
        None => Ok(data.to_owned()),
    }
}

pub(in crate::session) fn reference(bytes: &[u8]) -> String {
    format!("{BLOB_PREFIX}{:x}", Sha256::digest(bytes))
}

fn store(data: &str) -> Result<()> {
    if data.starts_with(BLOB_PREFIX) {
        return Ok(());
    }
    // Old transcripts can hold invalid or noncanonical payloads. Keep them
    // intact instead of replacing an unreadable block during an ordinary save.
    let Ok(bytes) = STANDARD.decode(data) else {
        return Ok(());
    };
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let path = blob_path(&digest)?;
    if !path.try_exists()? {
        storage::write_text_secret(&path, data)?;
    }
    Ok(())
}

/// The blob is only a cache. Snapshots and journals retain the inline bytes.
pub(in crate::session) fn cache(messages: &[StoredMessage]) {
    for message in messages {
        for block in &message.content {
            if let ContentBlock::Image { data, .. } = block
                && let Err(error) = store(data)
            {
                crate::logging::debug(&format!("Could not cache session image: {error:#}"));
            }
        }
    }
}

pub(in crate::session) fn hydrate(session_id: &str, messages: &mut [StoredMessage]) -> bool {
    let mut changed = false;
    for message in messages {
        if !message.content.iter().any(|block| {
            matches!(block, ContentBlock::Image { data, .. } if data.starts_with(BLOB_PREFIX))
        }) {
            continue;
        }
        changed = true;
        let mut ordinal = 0;
        for block in &mut message.content {
            let data = match block {
                ContentBlock::Image { data, .. } => data,
                ContentBlock::Text { text, .. } if super::consumes_image_ordinal(text) => {
                    ordinal += 1;
                    continue;
                }
                _ => continue,
            };
            let image_ordinal = ordinal;
            ordinal += 1;
            if !is_reference(data) {
                continue;
            }
            match resolve(data) {
                Ok(payload) => *data = payload,
                Err(error) => {
                    let id = super::image_id(session_id, &message.id, image_ordinal);
                    *block = ContentBlock::Text {
                        text: format!("{UNAVAILABLE_PREFIX}{id}. {error:#}]\n"),
                        cache_control: None,
                    };
                }
            }
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_legacy_blob_is_text_not_an_empty_image() {
        let _lock = storage::lock_test_env();
        let reference = reference(uuid::Uuid::new_v4().as_bytes());
        let mut messages = [serde_json::from_value::<StoredMessage>(serde_json::json!({
            "id": "message",
            "role": "user",
            "content": [
                {"type":"image", "media_type":"image/png", "data": reference},
                {"type":"image", "media_type":"image/png", "data":"aW1hZ2U="}
            ]
        }))
        .unwrap()];
        assert!(hydrate("missing-legacy-blob", &mut messages));
        let id = super::super::image_id("missing-legacy-blob", "message", 0);
        let digest = reference.strip_prefix(BLOB_PREFIX).unwrap();
        let path = blob_path(digest).unwrap();
        assert!(
            matches!(&messages[0].content[0], ContentBlock::Text { text, .. }
            if text.contains(&id) && text.contains(&path.display().to_string()))
        );
        assert!(
            matches!(&messages[0].content[1], ContentBlock::Image { data, .. }
            if data == "aW1hZ2U=")
        );
    }
}
