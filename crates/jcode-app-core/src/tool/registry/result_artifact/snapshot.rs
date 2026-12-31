//! Portable paging without reliable inode/change-time pairs. Cache only a
//! bounded index of hashes, never artifact bytes, descriptors or spool files.
//! Every page is read from the newly authorized session file and checked.
use super::{
    Digest, Read, Result, Seek, SeekFrom, Selection, Sha256, Value, ensure, read_selection,
};
use std::{
    collections::VecDeque,
    fs::File,
    io,
    sync::{Arc, LazyLock, Mutex},
};

const BLOCK: usize = 64 * 1024;
const MAX_BLOCKS: usize = 32 * 1024;
type Index = Arc<Vec<[u8; 32]>>;
type Cache = VecDeque<(String, u64, Index)>;
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(VecDeque::new()));

fn index(file: &mut File, handle: &str, size: u64) -> Result<Index> {
    if let Ok(cache) = CACHE.lock()
        && let Some((_, _, hashes)) = cache.iter().find(|(h, n, _)| h == handle && *n == size)
    {
        return Ok(Arc::clone(hashes));
    }
    file.rewind()?;
    let mut digest = Sha256::new();
    let mut hashes = Vec::new();
    let mut buf = vec![0; BLOCK];
    let mut left = size;
    while left > 0 {
        let len = left.min(BLOCK as u64) as usize;
        file.read_exact(&mut buf[..len])?;
        digest.update(&buf[..len]);
        hashes.push(Sha256::digest(&buf[..len]).into());
        left -= len as u64;
    }
    ensure!(
        file.metadata()?.len() == size && format!("result:{:x}", digest.finalize()) == handle,
        "invalid result artifact content"
    );
    let hashes = Arc::new(hashes);
    if let Ok(mut cache) = CACHE.lock() {
        if cache.len() >= 4 {
            cache.pop_front();
        }
        cache.push_back((handle.to_owned(), size, Arc::clone(&hashes)));
    }
    Ok(hashes)
}

struct Checked {
    file: File,
    size: u64,
    hashes: Index,
}

impl Read for Checked {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let pos = self.file.stream_position()?;
        if pos >= self.size || dst.is_empty() {
            return Ok(0);
        }
        let block = pos / BLOCK as u64;
        let start = block * BLOCK as u64;
        let mut bytes = vec![0; (self.size - start).min(BLOCK as u64) as usize];
        self.file.seek(SeekFrom::Start(start))?;
        self.file.read_exact(&mut bytes)?;
        if Sha256::digest(&bytes)[..] != self.hashes[block as usize] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid result artifact content",
            ));
        }
        let copied = (&bytes[(pos - start) as usize..]).read(dst)?;
        self.file.seek(SeekFrom::Start(pos + copied as u64))?;
        Ok(copied)
    }
}

impl Seek for Checked {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

pub(super) fn page(mut file: File, handle: &str, select: Selection, size: u64) -> Result<Value> {
    if size <= super::NATIVE_CONTEXT_MAX_BYTES as u64 || size > (BLOCK * MAX_BLOCKS) as u64 {
        // Always verify the entire original for small digests. An exceptionally
        // large spool is released as soon as its current selection is read.
        let mut snapshot = tempfile::spooled_tempfile(super::NATIVE_CONTEXT_MAX_BYTES);
        super::verify_contents(&mut file, handle, size, &mut snapshot)?;
        snapshot.rewind()?;
        return read_selection(snapshot, size, select);
    }
    let hashes = index(&mut file, handle, size)?;
    file.rewind()?;
    let mut checked = Checked { file, size, hashes };
    let output = read_selection(&mut checked, size, select)?;
    ensure!(
        checked.file.metadata()?.len() == size,
        "result changed during read"
    );
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn native_context_portable_pages_detect_rewrites_even_with_a_cached_index() -> Result<()> {
        let data = vec![3; super::super::NATIVE_CONTEXT_MAX_BYTES + 1];
        let mut file = tempfile::tempfile()?;
        file.write_all(&data)?;
        file.rewind()?;
        let handle = format!("result:{:x}", Sha256::digest(&data));
        let n = data.len() as u64;
        let select = || Selection::Bytes {
            offset: Some((BLOCK - 1) as u64),
            limit: Some(2),
        };
        assert_eq!(page(file.try_clone()?, &handle, select(), n)?["bytes"], 2);
        let first = index(&mut file, &handle, n)?;
        assert!(Arc::ptr_eq(&first, &index(&mut file, &handle, n)?));
        file.seek(SeekFrom::Start(BLOCK as u64))?;
        file.write_all(&[4])?;
        assert!(page(file.try_clone()?, &handle, select(), n).is_err());
        file.set_len(n + 1)?;
        assert!(page(file, &handle, select(), n + 1).is_err());
        Ok(())
    }
}
