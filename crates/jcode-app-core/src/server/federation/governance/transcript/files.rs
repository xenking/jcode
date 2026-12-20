//! Journal file operations for the governance transcript.

use std::{collections::BTreeMap, fs::OpenOptions, io::Write, path::Path};

use anyhow::{Context, Result};

use super::{JournalLine, MAX_RETAINED_ITEMS, SeatFloor, SwarmJournal, seat_key};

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

fn sync_file(file: &std::fs::File) -> std::io::Result<()> {
    #[cfg(test)]
    if FAIL_SYNC.replace(false) {
        return Err(std::io::Error::other("simulated journal sync failure"));
    }
    file.sync_all()
}

fn sync_parent(path: &Path) -> std::io::Result<()> {
    if cfg!(unix)
        && let Some(dir) = path.parent()
    {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

fn open_for_append(path: &Path) -> Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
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

pub(super) fn rewrite(path: &Path, state: &Path, journal: &SwarmJournal) -> Result<()> {
    let dir = path.parent().context("missing transcript directory")?;
    let body = encode_lines(&journal.entries)?;
    let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
    temporary
        .write_all(body.as_bytes())
        .with_context(|| format!("write retained transcript {}", path.display()))?;
    sync_file(temporary.as_file())
        .with_context(|| format!("sync retained transcript {}", path.display()))?;
    crate::storage::write_json_secret(state, &journal.floors)?;
    temporary
        .persist(path)
        .with_context(|| format!("replace transcript journal {}", path.display()))?;
    sync_parent(path).with_context(|| format!("sync transcript directory {}", dir.display()))
}

pub(super) fn truncate_to(path: &Path, len: u64) -> Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .open(path)
        .with_context(|| format!("open {} for truncation", path.display()))?;
    file.set_len(len)
        .and_then(|()| sync_file(&file))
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
    let mut file = open_for_append(path)?;
    let write = file
        .write_all(body.as_bytes())
        .and_then(|()| sync_file(&file))
        .and_then(|()| {
            if original == 0 {
                sync_parent(path)
            } else {
                Ok(())
            }
        });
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

#[cfg(test)]
thread_local! {
    static FAIL_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
mod tests;
