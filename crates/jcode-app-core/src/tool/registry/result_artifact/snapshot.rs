//! Portable paging without reliable inode/change-time pairs. Cache only a
//! bounded index of hashes, never artifact bytes, descriptors or spool files.
//! Every page is read from the newly authorized session file and checked.
use super::{
    Digest, Read, Result, Seek, SeekFrom, Selection, Sha256, Value, ensure, read_selection,
};
use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Write},
    sync::{Arc, LazyLock, Mutex},
};

const BLOCK: usize = 64 * 1024;
const MAX_BLOCKS: usize = 32 * 1024;
// One MiB of hashes per entry, independent of the artifact length.
fn block_size(size: u64) -> u64 {
    size.div_ceil(MAX_BLOCKS as u64).max(BLOCK as u64)
}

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
    let width = block_size(size);
    let mut buf = vec![0; BLOCK];
    let mut left = size;
    while left > 0 {
        let mut block = Sha256::new();
        let mut remaining = left.min(width);
        left -= remaining;
        while remaining > 0 {
            let n = remaining.min(BLOCK as u64) as usize;
            file.read_exact(&mut buf[..n])?;
            digest.update(&buf[..n]);
            block.update(&buf[..n]);
            remaining -= n as u64;
        }
        hashes.push(block.finalize().into());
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
    verified: Option<u64>,
    bytes: tempfile::SpooledTempFile,
}

impl Read for Checked {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let pos = self.file.stream_position()?;
        if pos >= self.size || dst.is_empty() {
            return Ok(0);
        }
        let width = block_size(self.size);
        let block = pos / width;
        let start = block * width;
        if self.verified != Some(block) {
            self.verified = None;
            self.bytes = tempfile::spooled_tempfile(super::NATIVE_CONTEXT_MAX_BYTES);
            self.file.seek(SeekFrom::Start(start))?;
            let mut digest = Sha256::new();
            let mut buf = vec![0; BLOCK];
            let mut remaining = (self.size - start).min(width);
            while remaining > 0 {
                let n = remaining.min(BLOCK as u64) as usize;
                self.file.read_exact(&mut buf[..n])?;
                digest.update(&buf[..n]);
                self.bytes.write_all(&buf[..n])?;
                remaining -= n as u64;
            }
            if digest.finalize()[..] != self.hashes[block as usize] {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid result artifact content",
                ));
            }
            self.verified = Some(block);
        }
        self.bytes.seek(SeekFrom::Start(pos - start))?;
        let copied = self.bytes.read(dst)?;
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
    if size <= super::NATIVE_CONTEXT_MAX_BYTES as u64 {
        let mut snapshot = Vec::with_capacity(size as usize);
        super::verify_contents(&mut file, handle, size, &mut snapshot)?;
        return read_selection(io::Cursor::new(snapshot), size, select);
    }
    let hashes = index(&mut file, handle, size)?;
    file.rewind()?;
    let mut checked = Checked {
        file,
        size,
        hashes,
        verified: None,
        bytes: tempfile::spooled_tempfile(super::NATIVE_CONTEXT_MAX_BYTES),
    };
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

    #[test]
    fn native_context_large_page_indexes_are_bounded() {
        for size in [2u64.pow(31) + 1, 2u64.pow(35), 2u64.pow(40)] {
            assert!(size.div_ceil(block_size(size)) <= MAX_BLOCKS as u64);
        }
    }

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
