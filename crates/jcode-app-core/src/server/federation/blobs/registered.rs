use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use anyhow::Result;
use jcode_federation_types::{AttachmentOffer, MessageId, Reply, SessionKey};
use tempfile::Builder;

use super::{
    space::private_dir,
    staging::{RegisteredFile, VerifiedBlob},
};

pub(super) const BYTE_CEILING: u64 = 4 << 30;
const MIN_BYTES_PER_FILE: u64 = 4096;

pub(super) struct Registered {
    root: PathBuf,
    reserved: Mutex<u64>,
}

impl Registered {
    pub(super) fn open(root: PathBuf) -> Result<Arc<Self>> {
        private_dir(&root)?;
        Ok(Arc::new(Self {
            root,
            reserved: Mutex::default(),
        }))
    }

    /// Count files left by past daemons and reserve the whole DM at once.
    /// In-flight registrations can be counted twice, but never missed by
    /// both the disk scan and the reservation. A later retry can reclaim
    /// room after a reservation ends or an owner deletes a saved file.
    pub(super) fn reserve(
        self: &Arc<Self>,
        offers: &[AttachmentOffer],
    ) -> Result<Option<Registration>> {
        let charge: u64 = offers
            .iter()
            .map(|offer| charged(offer.manifest.bytes))
            .sum();
        if !self.reserve_bytes(charge)? {
            return Ok(None);
        }
        Ok(Some(Registration {
            registry: self.clone(),
            charge,
            key: uuid::Uuid::new_v4(),
            files: Vec::new(),
            pack_charge: None,
        }))
    }

    fn reserve_bytes(&self, charge: u64) -> Result<bool> {
        let mut reserved = self.reserved.lock().unwrap_or_else(PoisonError::into_inner);
        if disk_usage(&self.root, 2)?
            .saturating_add(*reserved)
            .saturating_add(charge)
            > BYTE_CEILING
        {
            return Ok(false);
        }
        *reserved += charge;
        Ok(true)
    }
}

pub(super) struct Registration {
    registry: Arc<Registered>,
    charge: u64,
    key: uuid::Uuid,
    files: Vec<RegisteredFile>,
    pack_charge: Option<PathBuf>,
}

impl Registration {
    pub(super) fn extend_for_pack(&mut self, wire_bytes: u64, stored_bytes: u64) -> Result<bool> {
        let extra = charged(stored_bytes).saturating_sub(charged(wire_bytes));
        if extra != 0 && !self.registry.reserve_bytes(extra)? {
            return Ok(false);
        }
        self.charge += extra;
        Ok(true)
    }

    pub(super) fn register_pack_charge(&mut self, message: &MessageId, bytes: u64) -> Result<()> {
        // The registry charges logical bytes. This sparse file accounts for
        // the pack and index without keeping a second copy of either.
        let ticket = Builder::new()
            .prefix(&format!("git-pack-{}-", message.as_str()))
            .tempfile_in(&self.registry.root)?;
        ticket.as_file().set_len(bytes)?;
        ticket.as_file().sync_all()?;
        self.pack_charge = Some(ticket.into_temp_path().keep()?);
        self.sync_root()
    }

    fn sync_root(&self) -> Result<()> {
        #[cfg(unix)]
        fs::File::open(&self.registry.root)?.sync_all()?;
        Ok(())
    }

    pub(super) fn register(
        &mut self,
        session: &SessionKey,
        message: &MessageId,
        index: usize,
        offer: &AttachmentOffer,
        blob: VerifiedBlob,
    ) -> Result<PathBuf> {
        let path = self
            .registry
            .root
            .join(session.as_str())
            .join(message.as_str())
            .join(format!(
                "{index}-{}-{}-{}",
                offer.manifest.hash, self.key, offer.name
            ));
        let file = blob.register_file(&path)?;
        let synced = file.sync();
        self.files.push(file);
        synced?;
        Ok(path)
    }

    pub(super) fn finish(mut self, reply: &Reply) {
        // Keep the debit unless publication was definitely refused. It may
        // cover objects already in Git even if the inbox reply was lost.
        if matches!(reply, Reply::Refused(_))
            && let Some(charge) = self.pack_charge.take()
            && let Err(error) = fs::remove_file(charge)
                .map_err(anyhow::Error::from)
                .and_then(|()| self.sync_root())
        {
            crate::logging::warn(&format!("federation Git quota rollback: {error:#}"));
        }
        for file in self.files.drain(..) {
            let result = match reply {
                Reply::Receipt(_) => file.complete(),
                Reply::Refused(_) => file.rollback(),
                // The inbox write may have landed. Keep the file it could reference.
                _ => continue,
            };
            if let Err(error) = result {
                crate::logging::warn(&format!(
                    "federation attachment registration cleanup: {error:#}"
                ));
            }
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut reserved = self
            .registry
            .reserved
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *reserved -= self.charge;
    }
}

fn charged(bytes: u64) -> u64 {
    bytes.max(MIN_BYTES_PER_FILE)
}

fn disk_usage(root: &Path, remaining_levels: u8) -> Result<u64> {
    let mut total = 0u64;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let size = if kind.is_dir() && remaining_levels > 0 {
            disk_usage(&entry.path(), remaining_levels - 1)?
        } else if kind.is_file() {
            charged(entry.metadata()?.len())
        } else {
            continue;
        };
        total = total.saturating_add(size);
        if total >= BYTE_CEILING {
            break;
        }
    }
    Ok(total)
}
