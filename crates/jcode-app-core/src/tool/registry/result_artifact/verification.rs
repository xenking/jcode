//! Cache only the identity of verified immutable files, never their contents.
//! Every page still opens the artifact through the session-scoped resolver.
use super::{Digest, Read, Result, Seek, Selection, Sha256, Value, ensure, read_selection};
use std::collections::VecDeque;
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::sync::{LazyLock, Mutex};

const CAPACITY: usize = 128;
static VERIFIED: LazyLock<Mutex<VecDeque<(Stamp, String)>>> =
    LazyLock::new(|| Mutex::new(VecDeque::new()));

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    fn of(file: &File) -> Result<Self> {
        let m = file.metadata()?;
        Ok(Self {
            device: m.dev(),
            inode: m.ino(),
            size: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        })
    }
}

fn verify(file: &mut File, handle: &str, stamp: Stamp) -> Result<bool> {
    if VERIFIED
        .lock()
        .is_ok_and(|seen| seen.iter().any(|(s, h)| *s == stamp && h == handle))
    {
        return Ok(false);
    }
    let mut digest = Sha256::new();
    let mut input = file.take(stamp.size + 1);
    let mut buffer = [0; 16 * 1024];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
    }
    ensure!(
        input.limit() == 1
            && format!("result:{:x}", digest.finalize()) == handle
            && Stamp::of(file)? == stamp,
        "invalid result artifact content"
    );
    file.rewind()?;
    if let Ok(mut cache) = VERIFIED.lock() {
        if cache.len() >= CAPACITY {
            cache.pop_front();
        }
        cache.push_back((stamp, handle.to_owned()));
    }
    Ok(true)
}

pub(super) fn page(mut file: File, handle: &str, select: Selection, size: u64) -> Result<Value> {
    let stamp = Stamp::of(&file)?;
    ensure!(stamp.size == size, "result changed before read");
    verify(&mut file, handle, stamp)?;
    let output = read_selection(&mut file, size, select)?;
    ensure!(Stamp::of(&file)? == stamp, "result changed during read");
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn native_context_reuses_verification_but_rejects_replaced_bytes() -> Result<()> {
        let mut file = tempfile::tempfile()?;
        file.write_all(b"1234")?;
        file.rewind()?;
        let handle = format!("result:{:x}", Sha256::digest(b"1234"));
        let stamp = Stamp::of(&file)?;
        assert!(verify(&mut file, &handle, stamp)?);
        assert!(!verify(&mut file, &handle, stamp)?);
        file.write_all(b"5678")?;
        file.rewind()?;
        let changed = Stamp::of(&file)?;
        assert!(verify(&mut file, &handle, changed).is_err());
        Ok(())
    }
}
