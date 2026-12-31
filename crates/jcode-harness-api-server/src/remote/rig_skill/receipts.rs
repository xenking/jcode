//! Completed operation replies, under the mutation lock of the authorized root.

use super::{
    Refusal,
    managed::ManagedSkills,
    projection::sha256_hex,
    root::{CREATE_FLAGS, READ_FLAGS, Root, report_cleanup, stage_name},
    scope::Scope,
};
use jcode_sys::{fchmod, geteuid, openat, renameat, renameat_noreplace, unlinkat};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
};

const TARGET: &std::ffi::CStr = c".openrig-projected-receipts.json";
const MAX_BYTES: usize = 16 * 1024 * 1024;
// Even a maximum-size prune reply has at most 4096 portable names of 128
// bytes. Reserve room before mutating so a full store fails closed.
const RESERVED_BYTES: usize = 1024 * 1024;

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Ledger {
    completed: BTreeMap<String, Entry>,
    managed: ManagedSkills,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    scope: Scope,
    kind: String,
    digest: String,
    result: Value,
}

/// Run after authorization and after taking the root lock. Transport IDs are
/// excluded from the canonical input and stored reply.
pub(super) fn run(
    root: &Root,
    scope: &Scope,
    operation_id: Option<&str>,
    kind: &str,
    input: impl Serialize,
    mutate: impl FnOnce(&mut ManagedSkills) -> Result<(Value, bool), Refusal>,
) -> Result<Value, Refusal> {
    if scope.rig().is_none() {
        return mutate(&mut ManagedSkills::default()).map(|(result, _)| result);
    }
    let (mut ledger, before, size) = read(root)?;
    let replay_key = if let Some(id) = operation_id {
        let digest = sha256_hex(&serde_json::to_vec(&input).map_err(invalid_data)?);
        if let Some(entry) = ledger.completed.get(id) {
            if entry.scope == *scope && entry.kind == kind && entry.digest == digest {
                return Ok(entry.result.clone());
            }
            return Err(Refusal::OperationConflict);
        }
        Some((id, digest))
    } else {
        None
    };
    if size > MAX_BYTES - RESERVED_BYTES {
        return Err(Refusal::Internal(
            "operation receipt store has no space for new entries".into(),
        ));
    }
    // Open the private journal stage before touching the projection. A failed
    // mutation never produces a completed entry.
    let name = stage_name(".openrig-receipts-stage-").map_err(filesystem)?;
    let file = openat(root, &name, CREATE_FLAGS, 0o600).map_err(filesystem)?;
    let mut published = false;
    let result = (|| {
        fchmod(&file, 0o600).map_err(filesystem)?;
        let (result, managed_changed) = mutate(&mut ledger.managed)?;
        if let Some((id, digest)) = replay_key {
            ledger.completed.insert(
                id.to_owned(),
                Entry {
                    scope: scope.clone(),
                    kind: kind.into(),
                    digest,
                    result: result.clone(),
                },
            );
        } else if !managed_changed {
            return Ok(result);
        }
        write(root, file, &name, before, &ledger)?;
        published = true;
        root.sync_all().map_err(filesystem)?;
        Ok(result)
    })();
    if !published {
        report_cleanup(unlinkat(root, &name, 0));
    }
    result
}

fn open(root: &Root) -> Result<Option<(File, Stamp)>, Refusal> {
    let file = match openat(root, TARGET, READ_FLAGS, 0) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(filesystem(error)),
    };
    let stamp = stamp(&file)?;
    Ok(Some((file, stamp)))
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Stamp(u64, u64, i64, i64);

fn stamp(file: &File) -> Result<Stamp, Refusal> {
    let meta = file.metadata().map_err(filesystem)?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != geteuid()
        || meta.mode() & 0o7777 != 0o600
    {
        return Err(Refusal::Denied(
            "operation receipts must be a single-link daemon-owned mode 0600 file".into(),
        ));
    }
    Ok(Stamp(
        meta.dev(),
        meta.ino(),
        meta.ctime(),
        meta.ctime_nsec(),
    ))
}

fn read(root: &Root) -> Result<(Ledger, Option<Stamp>, usize), Refusal> {
    let Some((mut file, before)) = open(root)? else {
        return Ok((Ledger::default(), None, 0));
    };
    let mut bytes = Vec::new();
    (&mut file)
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(filesystem)?;
    if bytes.len() > MAX_BYTES || stamp(&file)? != before {
        return Err(Refusal::Internal(
            "operation receipts are too large or changed while reading".into(),
        ));
    }
    let ledger: Ledger = serde_json::from_slice(&bytes).map_err(invalid_data)?;
    if !ledger.managed.validate()
        || ledger
            .completed
            .values()
            .any(|entry| !entry.result.is_object())
    {
        return Err(Refusal::Internal(
            "invalid stored projection manifest or operation result".into(),
        ));
    }
    Ok((ledger, Some(before), bytes.len()))
}

fn write(
    root: &Root,
    mut file: File,
    stage: &std::ffi::CStr,
    before: Option<Stamp>,
    ledger: &Ledger,
) -> Result<(), Refusal> {
    let bytes = serde_json::to_vec(ledger).map_err(invalid_data)?;
    if bytes.len() > MAX_BYTES {
        return Err(Refusal::Internal("operation receipts exceed 16 MiB".into()));
    }
    file.write_all(&bytes).map_err(filesystem)?;
    file.sync_all().map_err(filesystem)?;
    if open(root)?.map(|(_, stamp)| stamp) != before {
        return Err(Refusal::Internal(
            "operation receipts changed during mutation".into(),
        ));
    }
    if before.is_some() {
        renameat(root, stage, root, TARGET)
    } else {
        renameat_noreplace(root, stage, root, TARGET)
    }
    .map_err(filesystem)
}

fn invalid_data(error: serde_json::Error) -> Refusal {
    Refusal::Internal(format!(
        "invalid operation receipt data ({:?})",
        error.classify()
    ))
}

fn filesystem(error: io::Error) -> Refusal {
    Refusal::Internal(format!("could not access operation receipts: {error}"))
}
