//! Non-Unix paging. Check the caller's session on every open, then serve
//! only bytes that were hashed into the requested immutable snapshot.
use super::{NATIVE_CONTEXT_MAX_BYTES, Result, ensure, verify_contents};
use std::{
    collections::VecDeque,
    fs::File,
    sync::{Arc, LazyLock, Mutex},
    time::SystemTime,
};

type Snapshot = Arc<Mutex<tempfile::SpooledTempFile>>;
type Cache = VecDeque<(Key, Snapshot)>;
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(VecDeque::new()));

#[derive(PartialEq)]
struct Key {
    session: String,
    handle: String,
    len: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
}

pub(super) fn open(mut file: File, session: &str, handle: &str, size: u64) -> Result<Snapshot> {
    let metadata = file.metadata()?;
    ensure!(metadata.len() == size, "result changed before read");
    let key = Key {
        session: session.into(),
        handle: handle.into(),
        len: size,
        modified: metadata.modified()?,
        created: metadata.created().ok(),
    };
    if let Ok(cache) = CACHE.lock()
        && let Some((_, snapshot)) = cache.iter().find(|(known, _)| *known == key)
    {
        return Ok(Arc::clone(snapshot));
    }
    let mut spool = tempfile::spooled_tempfile(NATIVE_CONTEXT_MAX_BYTES);
    verify_contents(&mut file, handle, size, &mut spool)?;
    let snapshot = Arc::new(Mutex::new(spool));
    // Bound open temporary files and memory. Hashing and paging happen
    // outside the global lock so one busy session cannot stall the others.
    if let Ok(mut cache) = CACHE.lock() {
        if cache.len() >= 4 {
            cache.pop_front();
        }
        cache.push_back((key, Arc::clone(&snapshot)));
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::super::super::{Digest, Sha256};
    use super::*;
    use std::io::{Seek, Write};

    #[test]
    fn native_context_snapshot_reuses_verified_pages_and_rejects_growth() -> Result<()> {
        let data = vec![3; NATIVE_CONTEXT_MAX_BYTES + 1];
        let mut file = tempfile::tempfile()?;
        file.write_all(&data)?;
        file.rewind()?;
        let handle = format!("result:{:x}", Sha256::digest(&data));
        let n = data.len() as u64;
        let first = open(file.try_clone()?, "test", &handle, n)?;
        let second = open(file.try_clone()?, "test", &handle, n)?;
        assert!(Arc::ptr_eq(&first, &second));
        file.set_len(n + 1)?;
        file.rewind()?;
        assert!(open(file, "test", &handle, n + 1).is_err());
        Ok(())
    }
}
