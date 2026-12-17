//! The sending side's view of each receiver's event stream: the last cursor
//! applied, persisted at `<dir>/<receiver>`, so a reconnect resumes there.

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
};

use jcode_federation_types::{Cursor, DaemonId, Event, EventKind, EventOrder};

pub(super) struct Observed {
    dir: PathBuf,
    receivers: Mutex<HashMap<DaemonId, EventOrder>>,
}

impl Observed {
    pub(super) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            receivers: Mutex::default(),
        }
    }

    pub(super) fn applied(&self, receiver: DaemonId) -> Cursor {
        self.with(receiver, |order| order.applied())
    }

    /// Apply an event once, in cursor order, and persist the new position.
    pub(super) fn apply(&self, receiver: DaemonId, event: Event) {
        let (ready, applied) = self.with(receiver, |order| (order.accept(event), order.applied()));
        if ready.is_empty() {
            return;
        }
        for event in ready {
            let (phase, message) = match event.kind {
                EventKind::MessageAccepted { message, .. } => ("accepted", message),
                EventKind::MessageDelivered { message } => ("delivered", message),
                EventKind::MessageDropped { message } => ("dropped", message),
            };
            crate::logging::event_info(
                "FEDERATION_EVENT",
                vec![
                    ("receiver", receiver.to_string()),
                    ("cursor", event.cursor.0.to_string()),
                    ("phase", phase.to_string()),
                    ("message", message.to_string()),
                ],
            );
        }
        let path = self.dir.join(receiver.to_string());
        // A lost cursor only replays events this side applies once anyway.
        if let Err(error) = crate::storage::write_json_cache(&path, &applied) {
            crate::logging::warn(&format!("federation cursor not saved: {error:#}"));
        }
    }

    fn with<T>(&self, receiver: DaemonId, use_order: impl FnOnce(&mut EventOrder) -> T) -> T {
        let mut receivers = self
            .receivers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let order = receivers.entry(receiver).or_insert_with(|| {
            EventOrder::after(saved_cursor(&self.dir.join(receiver.to_string())))
        });
        use_order(order)
    }
}

/// The last cursor saved for one receiver. A missing or unreadable file
/// starts from the first cursor, which only replays events this side applies
/// once anyway.
fn saved_cursor(path: &Path) -> Cursor {
    let saved = match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(anyhow::Error::from),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Cursor::default(),
        Err(error) => Err(error.into()),
    };
    saved.unwrap_or_else(|error| {
        crate::logging::warn(&format!(
            "federation cursor {} unreadable, replaying: {error:#}",
            path.display()
        ));
        Cursor::default()
    })
}
