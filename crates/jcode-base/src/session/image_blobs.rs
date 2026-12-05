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

pub(in crate::session) fn store(data: &str) -> Result<Option<String>> {
    if data.starts_with(BLOB_PREFIX) {
        return Ok(None);
    }
    // Old transcripts can hold invalid or noncanonical payloads. Keep them
    // intact instead of replacing an unreadable block during an ordinary save.
    let Ok(bytes) = STANDARD.decode(data) else {
        return Ok(None);
    };
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let path = blob_path(&digest)?;
    if !path.try_exists()? {
        storage::write_text_secret(&path, data)?;
    }
    Ok(Some(format!("{BLOB_PREFIX}{digest}")))
}

/// Build a disk-only transcript. The model and render projections still see
/// ordinary, usable image blocks, and image-free messages keep their shared Arc.
pub(in crate::session) fn externalize(
    messages: &[StoredMessage],
) -> Result<Option<Vec<StoredMessage>>> {
    if !messages.iter().any(|message| {
        message.content.iter().any(|block| {
            matches!(block, ContentBlock::Image { data, .. } if !data.starts_with(BLOB_PREFIX))
        })
    }) {
        return Ok(None);
    }
    let mut messages = messages.to_vec();
    for message in &mut messages {
        if !message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image { .. }))
        {
            continue;
        }
        for block in &mut message.content {
            if let ContentBlock::Image { data, .. } = block
                && let Some(reference) = store(data)?
            {
                *data = reference;
            }
        }
    }
    Ok(Some(messages))
}

pub(in crate::session) fn hydrate(messages: &mut [StoredMessage]) {
    for message in messages {
        if !message.content.iter().any(|block| {
            matches!(block, ContentBlock::Image { data, .. } if data.starts_with(BLOB_PREFIX))
        }) {
            continue;
        }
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
}
