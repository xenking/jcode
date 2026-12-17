use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use iroh::EndpointId;

/// What an allowed key may do on this daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum PeerRole {
    /// The owner's own Desktop or CLI: the full Harness API as a remote client.
    OwnerDevice,
    /// Another daemon: hello, ping and the published session list only.
    Daemon,
    /// An enrolled OpenRig or other governance service, on governance ALPN only.
    Governance,
}

impl PeerRole {
    const ALL: [Self; 3] = [Self::OwnerDevice, Self::Daemon, Self::Governance];

    /// The spelling in the peers file and on the command line.
    fn name(self) -> &'static str {
        match self {
            Self::OwnerDevice => "owner-device",
            Self::Daemon => "daemon",
            Self::Governance => "governance",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|role| role.name() == text)
    }
}

impl fmt::Display for PeerRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Peer {
    role: PeerRole,
    label: String,
}

/// `$JCODE_HOME/iroh/peers`, one `<endpoint-id> role=<role> <label>` per line.
/// A line without `role=` predates roles and means `owner-device`.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct PeerAllowlist(BTreeMap<EndpointId, Peer>);

const ROLE_PREFIX: &str = "role=";

impl PeerAllowlist {
    pub(super) fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).with_context(|| format!("parse {}", path.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
        }
    }

    pub(super) fn parse(text: &str) -> Result<Self> {
        let mut peers = BTreeMap::new();
        for (index, line) in text.lines().enumerate() {
            let line_no = index + 1;
            let (id, rest) = line
                .split_once(char::is_whitespace)
                .with_context(|| format!("line {line_no}: expected <endpoint-id> <label>"))?;
            let id = id
                .parse::<EndpointId>()
                .with_context(|| format!("line {line_no}: invalid endpoint ID"))?;
            let rest = rest.trim_start();
            let (role, label) = match rest.strip_prefix(ROLE_PREFIX) {
                Some(tagged) => {
                    let (role, label) = tagged
                        .split_once(char::is_whitespace)
                        .unwrap_or((tagged, ""));
                    let role = PeerRole::parse(role)
                        .with_context(|| format!("line {line_no}: unknown role {role:?}"))?;
                    (role, label)
                }
                None => (PeerRole::OwnerDevice, rest),
            };
            let label = label.trim();
            validate_label(label).with_context(|| format!("line {line_no}"))?;
            let peer = Peer {
                role,
                label: label.to_owned(),
            };
            if peers.insert(id, peer).is_some() {
                bail!("line {line_no}: duplicate endpoint ID");
            }
        }
        Ok(Self(peers))
    }

    pub(super) fn role(&self, id: EndpointId) -> Option<PeerRole> {
        self.0.get(&id).map(|peer| peer.role)
    }

    pub(super) fn allow(dir: &Path, id: EndpointId, label: &str, role: PeerRole) -> Result<()> {
        validate_label(label)?;
        let label = label.trim().to_owned();
        Self::edit(dir, |peers| {
            peers.0.insert(id, Peer { role, label });
        })
    }

    /// Remove a key. Returns whether it was on the list.
    pub(super) fn revoke(dir: &Path, id: EndpointId) -> Result<bool> {
        Self::edit(dir, |peers| peers.0.remove(&id).is_some())
    }

    /// Change the list under its lock and publish it with one rename, so a
    /// running listener never reads a half-written file.
    fn edit<T>(dir: &Path, change: impl FnOnce(&mut Self) -> T) -> Result<T> {
        fs::create_dir_all(dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("peers.lock"))?;
        lock.lock()?;
        let path = dir.join("peers");
        let mut peers = Self::load(&path)?;
        let changed = change(&mut peers);
        let mut output = tempfile::NamedTempFile::new_in(dir)?;
        for (id, Peer { role, label }) in &peers.0 {
            writeln!(output, "{id} {ROLE_PREFIX}{role} {label}")?;
        }
        output.as_file().sync_all()?;
        output.persist(path).context("publish iroh allowlist")?;
        Ok(changed)
    }
}

fn validate_label(label: &str) -> Result<()> {
    ensure!(
        !label.trim().is_empty() && !label.chars().any(char::is_control),
        "label must be nonempty and contain no control characters"
    );
    ensure!(
        !label.trim_start().starts_with(ROLE_PREFIX),
        "label must not start with `{ROLE_PREFIX}`"
    );
    Ok(())
}
