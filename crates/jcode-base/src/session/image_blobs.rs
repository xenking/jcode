use crate::session::{ContentBlock, StoredMessage};
use crate::storage;
use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

const BLOB_PREFIX: &str = "jcode-blob:sha256:";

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
            std::fs::read_to_string(&path)
                .with_context(|| format!("session image blob {digest} is unavailable"))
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

pub(in crate::session) fn hydrate(messages: &mut [StoredMessage]) -> bool {
    let mut changed = false;
    for message in messages {
        if !message.content.iter().any(|block| {
            matches!(block, ContentBlock::Image { data, .. } if data.starts_with(BLOB_PREFIX))
        }) {
            continue;
        }
        changed = true;
        for block in &mut message.content {
            if let ContentBlock::Image { data, .. } = block
                && data.starts_with(BLOB_PREFIX)
            {
                match resolve(data) {
                    Ok(payload) => *data = payload,
                    Err(error) => {
                        crate::logging::warn(&format!("{error:#}"));
                        data.clear();
                    }
                }
            }
        }
    }
    changed
}
