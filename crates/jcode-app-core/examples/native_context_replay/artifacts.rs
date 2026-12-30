use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

pub(super) enum Original {
    Inline,
    Verified(String),
    Missing,
    Unknown,
}

#[derive(Deserialize)]
struct Descriptor<'a> {
    handle: &'a str,
    bytes: u64,
}

// Keep one verified original in memory at a time. Larger copies are excluded
// from replay even if they exist, so they are accounted for as unknown.
const MAX_ORIGINAL_BYTES: u64 = 64 * 1024 * 1024;

pub(super) fn looks_transformed(content: &str) -> bool {
    content.starts_with("Result stored (")
        || content.starts_with("[elided tool_result ")
        || content.contains("[Original: use read_result result:")
        || content.contains("[Tool output truncated by jcode:")
}

pub(super) fn original(home: &Path, session: &str, content: &str) -> Original {
    let (handle, expected) = if let Some(receipt) = content.strip_prefix("Result stored (") {
        let Some((bytes, suffix)) = receipt.split_once(" bytes)") else {
            return Original::Unknown;
        };
        let Ok(bytes) = bytes.parse::<u64>() else {
            return Original::Unknown;
        };
        if let Some(descriptor) = suffix.strip_prefix(". Use read_result.\n") {
            let Ok(descriptor) = serde_json::from_str::<Descriptor<'_>>(descriptor) else {
                return Original::Unknown;
            };
            if descriptor.bytes != bytes {
                return Original::Unknown;
            }
            (descriptor.handle, Some(bytes))
        } else if let Some(handle) = suffix.strip_prefix(": ") {
            (
                handle.split(['.', '\n']).next().unwrap_or_default(),
                Some(bytes),
            )
        } else {
            return Original::Unknown;
        }
    } else if content.starts_with("[elided tool_result ") {
        let Some((_, handle)) = content
            .strip_suffix(']')
            .and_then(|receipt| receipt.rsplit_once("; use read_result "))
        else {
            return Original::Unknown;
        };
        (handle, None)
    } else if let Some((_, handle)) = content.rsplit_once("\n[Original: use read_result ") {
        let Some(handle) = handle.strip_suffix(']') else {
            return Original::Unknown;
        };
        (handle, None)
    } else if content.contains("[Tool output truncated by jcode:") {
        return Original::Unknown;
    } else {
        return Original::Inline;
    };

    let Some(digest) = handle.strip_prefix("result:") else {
        return Original::Unknown;
    };
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || session.is_empty()
        || !session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    {
        return Original::Unknown;
    }
    let directory = home.join("session-tool-results").join(session);
    match directory.canonicalize() {
        Ok(resolved) if resolved == directory => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Original::Missing,
        _ => return Original::Unknown,
    }
    let path = directory.join(digest);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Original::Missing,
        _ => return Original::Unknown,
    };
    if metadata.len() > MAX_ORIGINAL_BYTES || expected.is_some_and(|size| size != metadata.len()) {
        return Original::Unknown;
    }
    let mut text = String::new();
    let Ok(file) = File::open(path) else {
        return Original::Unknown;
    };
    if file
        .take(metadata.len() + 1)
        .read_to_string(&mut text)
        .is_err()
        || text.len() as u64 != metadata.len()
        || format!("{:x}", Sha256::digest(text.as_bytes())) != digest
    {
        return Original::Unknown;
    }
    Original::Verified(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_matching_session_copy_recovers() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let content = "sample original";
        let digest = format!("{:x}", Sha256::digest(content.as_bytes()));
        let receipt = format!(
            "Result stored ({} bytes): result:{digest}. Use read_result.",
            content.len()
        );
        let path = home
            .join("session-tool-results/session-example")
            .join(digest);
        assert!(matches!(
            original(&home, "session-example", &receipt),
            Original::Missing
        ));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        assert!(
            matches!(original(&home, "session-example", &receipt), Original::Verified(text) if text == content)
        );
        assert!(matches!(
            original(&home, "other", &receipt),
            Original::Missing
        ));
        fs::write(&path, "sample changed!").unwrap();
        assert!(matches!(
            original(&home, "session-example", &receipt),
            Original::Unknown
        ));
    }
}
