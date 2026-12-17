//! `$JCODE_HOME/federation/links`: the explicit pairings that let a local
//! session exchange direct messages with one session on another daemon.
//!
//! One line per pairing: `<local-session> <name>@<peer> <daemon-id>
//! <remote-session>`. The address is what people and models type and read on
//! this machine. It is never stored as a key and never crosses the wire. Each
//! side keeps its own line, so a message flows only between two sessions that
//! both owners paired.

use std::{
    fmt,
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
    str::FromStr,
};

use anyhow::{Context, Result, bail, ensure};
use jcode_federation_types::{DaemonId, SessionKey};

/// `fox@ai-core`: a session's name and a label for the daemon that runs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteAddress {
    name: String,
    peer: String,
}

impl RemoteAddress {
    const MAX_PART: usize = 64;

    pub(super) fn host(&self) -> &str {
        &self.peer
    }

    fn valid_part(part: &str) -> bool {
        !part.is_empty()
            && part.len() <= Self::MAX_PART
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    }
}

impl FromStr for RemoteAddress {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let (name, peer) = text
            .split_once('@')
            .with_context(|| format!("{text:?} is not a remote address like fox@ai-core"))?;
        ensure!(
            Self::valid_part(name) && Self::valid_part(peer),
            "{text:?}: each side of `@` needs 1 to 64 letters, digits, `_`, `-` or `.`"
        );
        Ok(Self {
            name: name.to_owned(),
            peer: peer.to_owned(),
        })
    }
}

impl fmt::Display for RemoteAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.name, self.peer)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub local: SessionKey,
    pub address: RemoteAddress,
    pub daemon: DaemonId,
    pub remote: SessionKey,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Links(Vec<Link>);

impl Links {
    pub fn path() -> Result<PathBuf> {
        Ok(crate::storage::jcode_dir()?
            .join("federation")
            .join("links"))
    }

    /// A missing file links nothing.
    pub fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).with_context(|| format!("parse {}", path.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
        }
    }

    fn parse(text: &str) -> Result<Self> {
        let mut links = Self::default();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line_no = index + 1;
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [local, address, daemon, remote] = fields[..] else {
                bail!(
                    "line {line_no}: expected <local-session> <name@peer> <daemon-id> <remote-session>"
                );
            };
            let link = Link {
                local: local.parse().with_context(|| format!("line {line_no}"))?,
                address: address.parse().with_context(|| format!("line {line_no}"))?,
                daemon: daemon.parse().with_context(|| format!("line {line_no}"))?,
                remote: remote.parse().with_context(|| format!("line {line_no}"))?,
            };
            links
                .insert(link)
                .with_context(|| format!("line {line_no}"))?;
        }
        Ok(links)
    }

    fn insert(&mut self, link: Link) -> Result<()> {
        ensure!(
            self.outbound(link.local.as_str(), &link.address).is_none(),
            "{} already names a session for {}",
            link.address,
            link.local
        );
        ensure!(
            self.inbound(link.daemon, &link.remote, &link.local)
                .is_none(),
            "{} is already paired with that remote session",
            link.local
        );
        self.0.push(link);
        Ok(())
    }

    /// The pairing a local sender uses to reach `address`.
    pub fn outbound(&self, local: &str, address: &RemoteAddress) -> Option<&Link> {
        self.0
            .iter()
            .find(|link| link.local.as_str() == local && link.address == *address)
    }

    /// The pairing that lets session `from` on daemon `daemon` reach `to` here.
    pub fn inbound(&self, daemon: DaemonId, from: &SessionKey, to: &SessionKey) -> Option<&Link> {
        self.0
            .iter()
            .find(|link| link.daemon == daemon && link.remote == *from && link.local == *to)
    }

    /// The first label this daemon uses for `daemon` in its own links.
    pub fn peer_label(&self, daemon: DaemonId) -> Option<String> {
        self.0
            .iter()
            .find(|link| link.daemon == daemon)
            .map(|link| link.address.host().to_owned())
    }

    /// Every distinct label this daemon uses for a peer.
    pub fn peer_labels(&self) -> Vec<String> {
        let mut labels: Vec<String> = Vec::new();
        for link in &self.0 {
            let label = link.address.host().to_owned();
            if !labels.contains(&label) {
                labels.push(label);
            }
        }
        labels
    }

    /// The peer a label names in this daemon's links.
    pub fn peer_for_label(&self, label: &str) -> Option<DaemonId> {
        self.0
            .iter()
            .find(|link| link.address.host() == label)
            .map(|link| link.daemon)
    }

    /// Local sessions paired with a session on `daemon`, as the owner-UI
    /// targets for cards raised by that daemon's seats.
    pub fn locals_for_daemon(&self, daemon: DaemonId) -> Vec<String> {
        let mut locals: Vec<String> = self
            .0
            .iter()
            .filter(|link| link.daemon == daemon)
            .map(|link| link.local.as_str().to_owned())
            .collect();
        locals.sort();
        locals.dedup();
        locals
    }

    /// This machine's own name for a peer daemon, from its links.
    pub fn name_for_daemon(&self, daemon: DaemonId) -> Option<String> {
        self.0
            .iter()
            .filter(|link| link.daemon == daemon)
            .map(|link| link.address.host())
            .min()
            .map(str::to_owned)
    }

    pub fn link(path: &Path, link: Link) -> Result<()> {
        Self::edit(path, |links| links.insert(link))
    }

    /// Remove a pairing. Returns whether it existed.
    pub fn unlink(path: &Path, local: &SessionKey, address: &RemoteAddress) -> Result<bool> {
        Self::edit(path, |links| {
            let before = links.0.len();
            links
                .0
                .retain(|link| !(link.local == *local && link.address == *address));
            Ok(links.0.len() != before)
        })
    }

    /// Change the file under its lock and publish it with one rename, so a
    /// reader never sees half a file.
    fn edit<T>(path: &Path, change: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let dir = path.parent().context("links path has no directory")?;
        fs::create_dir_all(dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("links.lock"))?;
        lock.lock()?;
        let mut links = Self::load(path)?;
        let changed = change(&mut links)?;
        let text: String = links
            .0
            .iter()
            .map(|link| {
                format!(
                    "{} {} {} {}\n",
                    link.local, link.address, link.daemon, link.remote
                )
            })
            .collect();
        crate::storage::write_bytes(path, text.as_bytes())?;
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn daemon(byte: u8) -> DaemonId {
        DaemonId::from_bytes([byte; 32])
    }

    fn key(text: &str) -> SessionKey {
        text.parse().unwrap()
    }

    #[test]
    fn addresses_parse_only_in_name_at_peer_form() {
        let address: RemoteAddress = "fox@ai-core".parse().unwrap();
        assert_eq!(address.to_string(), "fox@ai-core");
        for bad in [
            "fox",
            "@ai-core",
            "fox@",
            "fox@ai core",
            "a@b@c",
            "fox@ai/core",
        ] {
            assert!(bad.parse::<RemoteAddress>().is_err(), "{bad}");
        }
    }

    #[test]
    fn a_link_resolves_out_by_address_and_in_by_daemon_and_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("federation/links");
        let link = Link {
            local: key("session_owl"),
            address: "fox@ai-core".parse().unwrap(),
            daemon: daemon(1),
            remote: key("session_fox"),
        };
        Links::link(&path, link.clone()).unwrap();
        assert!(Links::link(&path, link.clone()).is_err());
        let links = Links::load(&path).unwrap();
        assert_eq!(links.outbound("session_owl", &link.address), Some(&link));
        assert_eq!(links.outbound("session_cat", &link.address), None);
        assert_eq!(
            links.inbound(daemon(1), &key("session_fox"), &key("session_owl")),
            Some(&link)
        );
        assert_eq!(
            links.inbound(daemon(2), &key("session_fox"), &key("session_owl")),
            None,
            "the same session ID on another daemon is a different sender"
        );
        assert!(Links::unlink(&path, &link.local, &link.address).unwrap());
        assert_eq!(Links::load(&path).unwrap(), Links::default());
    }

    #[test]
    fn a_malformed_line_names_its_number() {
        let error = Links::parse("# comment\nsession_owl fox@ai-core nothex session_fox\n")
            .unwrap_err()
            .to_string();
        assert!(error.contains("line 2"), "{error}");
    }
}
