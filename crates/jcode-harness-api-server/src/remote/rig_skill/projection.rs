//! Parse an `install_rig_skill` frame into a checked skill projection. Every
//! limit and digest is verified here, before anything touches the disk.

use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::PathBuf};

const MAX_FILES: usize = 64;
const MAX_DECODED_BYTES: usize = 1024 * 1024;
const MAX_PATH_BYTES: usize = 255;
const MAX_PATH_DEPTH: usize = 8;
const MAX_NAME_BYTES: usize = 128;
const MAX_LABEL_BYTES: usize = 256;
pub(super) const SKILL_MANIFEST: &str = "SKILL.md";

#[derive(Deserialize)]
struct WireRequest {
    seat: String,
    generation: String,
    working_dir: PathBuf,
    skill: WireSkill,
}

#[derive(Deserialize)]
struct WireSkill {
    name: String,
    version: u32,
    files: Vec<WireFile>,
}

#[derive(Deserialize)]
struct WireFile {
    path: String,
    sha256: String,
    content_base64: String,
}

/// A request whose shape, limits and digests have all been checked.
pub(super) struct InstallRequest {
    pub(super) working_dir: PathBuf,
    pub(super) receipt: Receipt,
    /// File contents in the receipt's order.
    pub(super) contents: Vec<Vec<u8>>,
}

/// What an install promises: one seat, generation and skill with these
/// files. The same request always yields the same receipt bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Receipt {
    pub(super) seat: String,
    pub(super) generation: String,
    pub(super) name: String,
    /// Sorted by path.
    pub(super) files: Vec<ReceiptFile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ReceiptFile {
    pub(super) path: String,
    pub(super) sha256: String,
}

impl Receipt {
    pub(super) fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = serde_json::to_vec_pretty(self).expect("a receipt always serializes");
        bytes.push(b'\n');
        bytes
    }
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) fn parse(frame: serde_json::Value) -> Result<InstallRequest, String> {
    let wire: WireRequest =
        serde_json::from_value(frame).map_err(|error| format!("malformed request: {error}"))?;
    check_label("seat", &wire.seat)?;
    check_label("generation", &wire.generation)?;
    if !wire.working_dir.is_absolute() {
        return Err("working_dir must be absolute".into());
    }
    let skill = wire.skill;
    if skill.version != 1 {
        return Err(format!("unsupported skill version {}", skill.version));
    }
    // `required` only tells the sender how to treat a failure, so it is not
    // read here: the install is the same either way.
    check_name(&skill.name)?;
    if skill.files.is_empty() || skill.files.len() > MAX_FILES {
        return Err(format!("a skill needs 1 to {MAX_FILES} files"));
    }
    let encoded: usize = skill.files.iter().map(|f| f.content_base64.len()).sum();
    if encoded > MAX_DECODED_BYTES.div_ceil(3) * 4 + 4 * MAX_FILES {
        return Err(format!("skill content exceeds {MAX_DECODED_BYTES} bytes"));
    }
    let mut files = skill.files;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    check_layout(files.iter().map(|file| file.path.as_str()))?;
    let mut decoded_total = 0;
    let mut receipt_files = Vec::with_capacity(files.len());
    let mut contents = Vec::with_capacity(files.len());
    for file in files {
        let content = base64::engine::general_purpose::STANDARD
            .decode(&file.content_base64)
            .map_err(|_| format!("{}: content_base64 is not base64", file.path))?;
        decoded_total += content.len();
        if decoded_total > MAX_DECODED_BYTES {
            return Err(format!("skill content exceeds {MAX_DECODED_BYTES} bytes"));
        }
        if !is_sha256_hex(&file.sha256) {
            return Err(format!(
                "{}: sha256 must be 64 lowercase hex digits",
                file.path
            ));
        }
        if sha256_hex(&content) != file.sha256 {
            return Err(format!("{}: content does not match its sha256", file.path));
        }
        receipt_files.push(ReceiptFile {
            path: file.path,
            sha256: file.sha256,
        });
        contents.push(content);
    }
    Ok(InstallRequest {
        working_dir: wire.working_dir,
        receipt: Receipt {
            seat: wire.seat,
            generation: wire.generation,
            name: skill.name,
            files: receipt_files,
        },
        contents,
    })
}

pub(super) fn check_label(field: &str, value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > MAX_LABEL_BYTES || value.chars().any(char::is_control) {
        return Err(format!(
            "{field} must be 1 to {MAX_LABEL_BYTES} bytes without control characters"
        ));
    }
    Ok(())
}

fn is_portable(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
}

fn check_name(name: &str) -> Result<(), String> {
    let bytes = name.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= MAX_NAME_BYTES
        && bytes[0].is_ascii_alphanumeric()
        && bytes.iter().copied().all(is_portable);
    if valid {
        Ok(())
    } else {
        Err(format!(
            "skill name must match [A-Za-z0-9][A-Za-z0-9._-]{{0,{}}}",
            MAX_NAME_BYTES - 1
        ))
    }
}

pub(super) fn is_sha256_hex(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Relative portable paths, one top-level manifest, and no two paths that
/// would land on the same entry of a case-insensitive file system.
fn check_layout<'a>(paths: impl Iterator<Item = &'a str>) -> Result<(), String> {
    let mut files = BTreeSet::new();
    let mut dirs = BTreeSet::new();
    let mut manifests = 0;
    for path in paths {
        let components: Vec<&str> = path.split('/').collect();
        let valid = path.len() <= MAX_PATH_BYTES
            && components.len() <= MAX_PATH_DEPTH
            && components.iter().all(|component| {
                !component.is_empty()
                    && !component.starts_with('.')
                    && component.bytes().all(is_portable)
            });
        if !valid {
            return Err(format!(
                "{path:?} must be a relative path of [A-Za-z0-9._-] components, none starting with a dot"
            ));
        }
        if path == SKILL_MANIFEST {
            manifests += 1;
        }
        if !files.insert(path.to_ascii_lowercase()) {
            return Err(format!("{path:?} collides with another file"));
        }
        for end in 1..components.len() {
            dirs.insert(components[..end].join("/").to_ascii_lowercase());
        }
    }
    if manifests != 1 {
        return Err(format!(
            "a skill needs exactly one top-level {SKILL_MANIFEST}"
        ));
    }
    if let Some(clash) = files.intersection(&dirs).next() {
        return Err(format!("{clash:?} is both a file and a directory"));
    }
    Ok(())
}
