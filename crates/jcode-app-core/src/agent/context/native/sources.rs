//! A projection needs proof of availability, never a second copy of the original.
//! On every request reopen the scoped path. Reuse a verified digest only while
//! the opened file's identity and both content and status timestamps match.
//! Search and restore always read and verify the bytes separately.

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

#[cfg(unix)]
impl From<std::fs::Metadata> for Stamp {
    fn from(meta: std::fs::Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

#[derive(Default)]
pub(super) struct Sources {
    #[cfg(unix)]
    stamps: std::collections::HashMap<String, Stamp>,
    #[cfg(unix)]
    owner: String,
    #[cfg(test)]
    pub(super) reads: usize,
}

impl Sources {
    pub(super) fn available(&mut self, sid: &str, handle: &str) -> bool {
        #[cfg(unix)]
        {
            if self.owner != sid {
                self.stamps.clear();
                sid.clone_into(&mut self.owner);
            }
            let stamp = || {
                crate::session::open_result_artifact(sid, handle)
                    .and_then(|file| Ok(Stamp::from(file.metadata()?)))
                    .ok()
            };
            let Some(before) = stamp() else {
                self.stamps.remove(handle);
                return false;
            };
            // A filesystem with second-resolution timestamps cannot reliably
            // distinguish same-sized writes within the same second.
            if before.changed.1 != 0
                && before.modified.1 != 0
                && self.stamps.get(handle) == Some(&before)
            {
                return true;
            }
            if !self.check(sid, handle) || stamp() != Some(before) {
                self.stamps.remove(handle);
                return false;
            }
            if self.stamps.len() == 192 {
                self.stamps.clear();
            }
            self.stamps.insert(handle.to_owned(), before);
            true
        }
        #[cfg(not(unix))]
        self.check(sid, handle)
    }

    fn check(&mut self, sid: &str, handle: &str) -> bool {
        #[cfg(test)]
        {
            self.reads += 1;
        }
        super::navigation::original(sid, handle).is_ok()
    }
}
