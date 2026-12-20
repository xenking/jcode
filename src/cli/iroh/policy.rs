//! The listener's live view of `$JCODE_HOME/iroh/peers` and
//! `$JCODE_HOME/iroh/published`. Both files are re-read while the daemon runs,
//! so `jcode iroh allow` and `jcode iroh revoke` apply without a restart.

use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::Result;
use jcode_harness_api_server::PublishedSessions;
use tokio::sync::watch;

use super::peers::PeerAllowlist;

const PEERS: &str = "peers";
/// One session ID per line. A `daemon` peer lists only these sessions.
const PUBLISHED: &str = "published";
/// How long a revoked key's live connection may outlast the revocation.
const RELOAD_EVERY: Duration = Duration::from_secs(1);

pub(super) struct Policy {
    dir: PathBuf,
    peers: watch::Sender<Arc<PeerAllowlist>>,
    published: watch::Sender<Arc<BTreeSet<String>>>,
}

impl Policy {
    /// Read both files. A malformed peer list stops the listener from starting.
    pub(super) fn load(dir: &Path) -> Result<Self> {
        let peers = PeerAllowlist::load(&dir.join(PEERS))?;
        Ok(Self {
            dir: dir.to_owned(),
            peers: watch::Sender::new(Arc::new(peers)),
            published: watch::Sender::new(Arc::new(load_published(&dir.join(PUBLISHED)))),
        })
    }

    /// Re-read both files and wake only the connections whose view changed.
    /// A peer list that stops parsing allows nobody until it is fixed.
    pub(super) fn reload(&self) {
        self.peers.send_if_modified(|current| {
            let next = PeerAllowlist::load(&self.dir.join(PEERS)).unwrap_or_else(|error| {
                if **current != PeerAllowlist::default() {
                    crate::logging::warn(&format!(
                        "iroh allowlist is unreadable, closing every peer: {error:#}"
                    ));
                }
                PeerAllowlist::default()
            });
            replace_if_changed(current, next)
        });
        self.published.send_if_modified(|current| {
            replace_if_changed(current, load_published(&self.dir.join(PUBLISHED)))
        });
    }

    pub(super) fn peers(&self) -> watch::Receiver<Arc<PeerAllowlist>> {
        self.peers.subscribe()
    }

    /// `$JCODE_HOME/iroh`, where every policy file lives.
    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(super) fn published(&self) -> PublishedSessions {
        self.published.subscribe()
    }

    /// Reload on a timer for as long as the listener runs.
    pub(super) async fn follow(self: Arc<Self>) {
        let mut tick = tokio::time::interval(RELOAD_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            self.reload();
        }
    }
}

fn replace_if_changed<T: PartialEq>(current: &mut Arc<T>, next: T) -> bool {
    if **current == next {
        return false;
    }
    *current = Arc::new(next);
    true
}

/// A missing or unreadable file publishes nothing.
fn load_published(path: &Path) -> BTreeSet<String> {
    match fs::read_to_string(path) {
        Ok(text) => text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(str::to_owned)
            .collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeSet::new(),
        Err(error) => {
            crate::logging::warn(&format!("read {}: {error}", path.display()));
            BTreeSet::new()
        }
    }
}
