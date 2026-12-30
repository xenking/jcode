use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use jcode_session_types::{Attachment, StoredAttachment, paste_marker};
use std::{
    io::{Read, Write},
    path::Path,
};

pub(crate) mod history;
pub(crate) mod reply;

const MAX_FILE_BYTES: usize = jcode_session_types::HISTORY_ATTACHMENT_LIMIT;
const MAX_TOTAL_BYTES: usize = 20 * 1024 * 1024;
/// Text above this size reaches the model as a saved-file reference, which it
/// reads in slices with its tools. Inlining is only for content small enough
/// to be worth spending context on unread: 64 KiB is roughly 16k tokens.
const MAX_INLINE_TEXT_BYTES: usize = 64 * 1024;

pub(crate) struct PreparedAttachments {
    pub text: String,
    pub images: Vec<(String, String)>,
    pub items: Vec<StoredAttachment>,
    positioned: Vec<(u32, String)>,
}

impl PreparedAttachments {
    pub fn apply_to(&self, content: &mut String) {
        let mut replacements: Vec<(usize, usize, &str)> = Vec::new();
        let mut unplaced = Vec::new();
        for (anchor, block) in &self.positioned {
            let marker = paste_marker(*anchor);
            match content.find(&marker) {
                Some(start) if !replacements.iter().any(|(at, ..)| *at == start) => {
                    replacements.push((start, marker.len(), block));
                }
                _ => unplaced.push(block),
            }
        }
        replacements.sort_unstable_by_key(|(start, ..)| *start);
        for (start, width, block) in replacements.into_iter().rev() {
            content.replace_range(start..start + width, block);
        }
        for block in unplaced {
            content.push_str(block);
        }
        content.push_str(&self.text);
    }
}

enum DecodedAttachment {
    File(String, String, Vec<u8>),
    Paste { text: String, anchor: Option<u32> },
}

/// Snapshot path-based files before acknowledging a queued prompt, so later
/// changes or removal of a client-local file cannot change its contents.
pub(super) fn normalize(attachments: Vec<Attachment>) -> Result<Vec<Attachment>> {
    let mut total = 0usize;
    let mut normalized = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        match attachment {
            Attachment::File {
                name,
                mime,
                size,
                data,
                path,
            } => {
                ensure!(
                    !name.is_empty() && !name.chars().any(char::is_control),
                    "Invalid attachment name"
                );
                ensure!(
                    !mime.is_empty() && !mime.chars().any(char::is_control),
                    "Invalid attachment MIME type"
                );
                ensure!(
                    size <= MAX_FILE_BYTES as u64,
                    "Attachment exceeds size limit"
                );
                let bytes = match (data, path) {
                    (Some(data), None) => {
                        ensure!(
                            data.len() <= MAX_FILE_BYTES.div_ceil(3) * 4,
                            "Attachment exceeds size limit"
                        );
                        STANDARD.decode(data).context("Invalid attachment base64")?
                    }
                    (None, Some(path)) => {
                        ensure!(
                            std::fs::metadata(&path)?.is_file(),
                            "Attachment path is not a file"
                        );
                        let mut options = std::fs::OpenOptions::new();
                        options.read(true);
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::OpenOptionsExt;
                            options.custom_flags(libc::O_NONBLOCK);
                        }
                        let file = options.open(path).context("Cannot open attachment")?;
                        ensure!(file.metadata()?.is_file(), "Attachment path is not a file");
                        let mut bytes = Vec::new();
                        file.take(MAX_FILE_BYTES as u64 + 1)
                            .read_to_end(&mut bytes)?;
                        bytes
                    }
                    _ => anyhow::bail!("Attachment needs exactly one of data or path"),
                };
                ensure!(
                    bytes.len() == size as usize,
                    "Attachment size does not match content"
                );
                total = total
                    .checked_add(bytes.len())
                    .context("Attachment size overflow")?;
                ensure!(
                    total <= MAX_TOTAL_BYTES,
                    "Attachments exceed total size limit"
                );
                normalized.push(Attachment::File {
                    name,
                    mime,
                    size,
                    data: Some(STANDARD.encode(bytes)),
                    path: None,
                });
            }
            Attachment::PastedText { text, anchor } => {
                total = total
                    .checked_add(text.len())
                    .context("Attachment size overflow")?;
                ensure!(
                    total <= MAX_TOTAL_BYTES,
                    "Attachments exceed total size limit"
                );
                normalized.push(Attachment::PastedText { text, anchor });
            }
            Attachment::Unknown => {}
        }
    }
    Ok(normalized)
}

pub(crate) fn prepare(dir: &Path, attachments: Vec<Attachment>) -> Result<PreparedAttachments> {
    let mut total = 0usize;
    let mut decoded = Vec::new();
    for attachment in attachments {
        match attachment {
            Attachment::File {
                name,
                mime,
                size,
                data,
                path,
            } => {
                ensure!(
                    !name.is_empty() && !name.chars().any(char::is_control),
                    "Invalid attachment name"
                );
                ensure!(
                    !mime.is_empty() && !mime.chars().any(char::is_control),
                    "Invalid attachment MIME type"
                );
                ensure!(
                    size <= MAX_FILE_BYTES as u64,
                    "Attachment exceeds size limit"
                );
                let bytes = match (data, path) {
                    (Some(data), None) => {
                        ensure!(
                            data.len() <= MAX_FILE_BYTES.div_ceil(3) * 4,
                            "Attachment exceeds size limit"
                        );
                        STANDARD.decode(data).context("Invalid attachment base64")?
                    }
                    (None, Some(path)) => {
                        ensure!(
                            std::fs::metadata(&path)?.is_file(),
                            "Attachment path is not a file"
                        );
                        let mut options = std::fs::OpenOptions::new();
                        options.read(true);
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::OpenOptionsExt;
                            options.custom_flags(libc::O_NONBLOCK);
                        }
                        let file = options.open(path).context("Cannot open attachment")?;
                        ensure!(file.metadata()?.is_file(), "Attachment path is not a file");
                        let mut bytes = Vec::new();
                        file.take(MAX_FILE_BYTES as u64 + 1)
                            .read_to_end(&mut bytes)?;
                        bytes
                    }
                    _ => anyhow::bail!("Attachment needs exactly one of data or path"),
                };
                ensure!(
                    bytes.len() == size as usize,
                    "Attachment size does not match content"
                );
                total = total
                    .checked_add(bytes.len())
                    .context("Attachment size overflow")?;
                ensure!(
                    total <= MAX_TOTAL_BYTES,
                    "Attachments exceed total size limit"
                );
                decoded.push(DecodedAttachment::File(name, mime, bytes));
            }
            Attachment::PastedText { text, anchor } => {
                total = total
                    .checked_add(text.len())
                    .context("Attachment size overflow")?;
                ensure!(
                    total <= MAX_TOTAL_BYTES,
                    "Attachments exceed total size limit"
                );
                decoded.push(DecodedAttachment::Paste { text, anchor });
            }
            Attachment::Unknown => {}
        }
    }
    let mut result = PreparedAttachments {
        text: String::new(),
        images: Vec::new(),
        items: Vec::new(),
        positioned: Vec::new(),
    };
    for attachment in decoded {
        let (name, mime, bytes) = match attachment {
            DecodedAttachment::File(name, mime, bytes) => (name, mime, bytes),
            DecodedAttachment::Paste { text, anchor } => {
                let block = paste_block(dir, &text, anchor)?;
                if let Some(anchor) = anchor {
                    result.positioned.push((anchor, block));
                } else {
                    result.text.push_str(&block);
                }
                result
                    .items
                    .push(StoredAttachment::PastedText { text, anchor });
                continue;
            }
        };
        let mut saved_path = None;
        if mime.starts_with("image/") {
            result.text.push_str(&format!(
                "\n\n[Attached image: {name} ({mime}, {} bytes)]",
                bytes.len()
            ));
            result.images.push((mime.clone(), STANDARD.encode(&bytes)));
        } else if (mime.starts_with("text/")
            || matches!(
                mime.as_str(),
                "application/json"
                    | "application/xml"
                    | "application/javascript"
                    | "application/x-yaml"
            )
            || is_code_filename(&name))
            && bytes.len() <= MAX_INLINE_TEXT_BYTES
            && std::str::from_utf8(&bytes).is_ok()
        {
            let body = std::str::from_utf8(&bytes)?;
            let inline = format!(
                "\n\n[Attachment: {name} ({mime}, {} bytes)]\n{body}",
                bytes.len()
            );
            if ["[#image ", "[image ", "[#img_"]
                .iter()
                .any(|marker| inline.contains(marker))
                || inline.ends_with(&format!(
                    "\n\n{}",
                    crate::prompt::SWARM_USER_MESSAGE_REMINDER
                ))
            {
                saved_path = Some(save(dir, &bytes)?.to_string_lossy().into_owned());
            }
            result.text.push_str(&inline);
        } else {
            let path = save(dir, &bytes)?;
            let hint = if bytes.len() > MAX_INLINE_TEXT_BYTES && std::str::from_utf8(&bytes).is_ok()
            {
                ". Too large to inline: read the parts you need from that file."
            } else {
                ""
            };
            result.text.push_str(&format!(
                "\n\n[Attachment: {name} ({mime}, {} bytes), saved at {}{hint}]",
                bytes.len(),
                path.display()
            ));
            saved_path = Some(path.to_string_lossy().into_owned());
        }
        result.items.push(StoredAttachment::File {
            name,
            mime,
            size: bytes.len() as u64,
            path: saved_path,
        });
    }
    Ok(result)
}

fn paste_block(dir: &Path, text: &str, anchor: Option<u32>) -> Result<String> {
    let name = anchor.map_or_else(|| "Pasted text".into(), |n| format!("Paste #{n}"));
    let kind = paste_kind(text);
    if text.len() > MAX_INLINE_TEXT_BYTES {
        let path = save(dir, text.as_bytes())?;
        return Ok(format!(
            "\n\n[{name}: {} bytes, {} lines, {kind}, saved at {}. Too large to inline: read the parts you need from that file.]\n\n",
            text.len(),
            text.lines().count(),
            path.display()
        ));
    }
    if anchor.is_none() {
        return Ok(format!("\n\n[Pasted text]\n{text}"));
    }
    let fence = "`".repeat(3.max(text.split(|c| c != '`').map(str::len).max().unwrap_or(0) + 1));
    Ok(format!(
        "\n\n[{name}: {kind}, {} bytes]\n{fence}{kind}\n{text}\n{fence}\n\n",
        text.len()
    ))
}

fn paste_kind(text: &str) -> &'static str {
    let lines = || text.lines().map(str::trim_start);
    if lines().any(|line| line.starts_with("# ") || line.starts_with("## ")) {
        "markdown"
    } else if lines().any(|line| {
        line.starts_with("const ")
            || line.starts_with("let ")
            || line.starts_with("async function ")
    }) && (text.contains("=>") || text.contains(';') || text.contains("await "))
    {
        "javascript"
    } else if matches!(text.trim_start().as_bytes().first(), Some(b'{' | b'['))
        && serde_json::from_str::<serde_json::Value>(text).is_ok()
    {
        "json"
    } else {
        "text"
    }
}

/// Write attachment bytes to a private file under the session's attachment dir.
fn save(dir: &Path, bytes: &[u8]) -> Result<std::path::PathBuf> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    let path = dir.join(uuid::Uuid::new_v4().to_string());
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&path)?.write_all(bytes)?;
    Ok(path)
}

fn is_code_filename(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "rs" | "py"
                    | "js"
                    | "jsx"
                    | "ts"
                    | "tsx"
                    | "go"
                    | "c"
                    | "h"
                    | "cc"
                    | "cpp"
                    | "hpp"
                    | "java"
                    | "kt"
                    | "swift"
                    | "rb"
                    | "sh"
                    | "bash"
                    | "zsh"
                    | "sql"
                    | "html"
                    | "css"
                    | "json"
                    | "yaml"
                    | "yml"
                    | "toml"
                    | "md"
                    | "txt"
                    | "xml"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    include!("attachment_tests.rs");
}
