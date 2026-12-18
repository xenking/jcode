//! Journal file operations for the governance transcript.

use std::{collections::BTreeMap, fs::OpenOptions, io::Write, path::Path};

use anyhow::{Context, Result};

use super::{JournalLine, MAX_RETAINED_ITEMS, SeatFloor, seat_key};

fn encode_lines(lines: &[JournalLine]) -> Result<String> {
    let mut body = String::new();
    for line in lines {
        body.push_str(&serde_json::to_string(line).context("encode transcript journal entry")?);
        body.push('\n');
    }
    Ok(body)
}

/// Keep only the newest retained items. Removed positions are remembered per
/// seat so a client resuming from one receives a gap.
pub(super) fn trim(
    entries: &mut Vec<JournalLine>,
    floors: &mut BTreeMap<String, SeatFloor>,
) -> bool {
    if entries.len() <= MAX_RETAINED_ITEMS {
        return false;
    }
    let excess = entries.len() - MAX_RETAINED_ITEMS;
    for line in entries.drain(..excess) {
        let key = seat_key(line.item.seat);
        if let Some(floor) = floors.get_mut(&key) {
            floor.evicted = floor.evicted.max(line.item.position.0);
        }
    }
    for floor in floors.values_mut() {
        floor.lost.retain(|range| range.through > floor.evicted);
    }
    true
}

fn open_owner_file(path: &Path, truncate: bool) -> Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.create(true).write(true);
    if truncate {
        options.truncate(true);
    } else {
        options.append(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(path)
        .with_context(|| format!("open transcript journal {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("secure transcript journal {}", path.display()))?;
    }
    Ok(file)
}

pub(super) fn rewrite(path: &Path, lines: &[JournalLine]) -> Result<()> {
    let temporary = path.with_extension("jsonl.tmp");
    let body = encode_lines(lines)?;
    let mut file = open_owner_file(&temporary, true)?;
    file.write_all(body.as_bytes())
        .with_context(|| format!("write transcript journal {}", temporary.display()))?;
    file.flush()
        .with_context(|| format!("flush transcript journal {}", temporary.display()))?;
    drop(file);
    std::fs::rename(&temporary, path)
        .with_context(|| format!("replace transcript journal {}", path.display()))?;
    Ok(())
}

pub(super) fn truncate_to(path: &Path, len: u64) -> Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .with_context(|| format!("open {} for truncation", path.display()))?;
    file.set_len(len)
        .with_context(|| format!("truncate {}", path.display()))
}

pub(super) fn append(path: &Path, lines: &[JournalLine]) -> Result<()> {
    let body = encode_lines(lines)?;
    let original = match std::fs::metadata(path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("stat transcript journal {}", path.display()));
        }
    };
    let mut file = open_owner_file(path, false)?;
    let write = file.write_all(body.as_bytes()).and_then(|()| file.flush());
    if let Err(error) = write {
        if let Err(truncate_error) = truncate_to(path, original) {
            crate::logging::warn(&format!(
                "governance transcript could not roll back partial append: {truncate_error:#}"
            ));
        }
        return Err(error).with_context(|| format!("append transcript journal {}", path.display()));
    }
    Ok(())
}
