use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use iroh::EndpointId;

#[derive(Default)]
pub(super) struct PeerAllowlist(BTreeMap<EndpointId, String>);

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
            let (id, label) = line
                .split_once(char::is_whitespace)
                .with_context(|| format!("line {line_no}: expected <endpoint-id> <label>"))?;
            let id = id
                .parse::<EndpointId>()
                .with_context(|| format!("line {line_no}: invalid endpoint ID"))?;
            let label = label.trim();
            validate_label(label).with_context(|| format!("line {line_no}"))?;
            if peers.insert(id, label.to_owned()).is_some() {
                bail!("line {line_no}: duplicate endpoint ID");
            }
        }
        Ok(Self(peers))
    }

    pub(super) fn contains(&self, id: EndpointId) -> bool {
        self.0.contains_key(&id)
    }

    pub(super) fn allow(dir: &Path, id: EndpointId, label: &str) -> Result<()> {
        validate_label(label)?;
        fs::create_dir_all(dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("peers.lock"))?;
        lock.lock()?;
        let path = dir.join("peers");
        let mut peers = Self::load(&path)?;
        peers.0.insert(id, label.trim().to_owned());
        let mut output = tempfile::NamedTempFile::new_in(dir)?;
        for (id, label) in peers.0 {
            writeln!(output, "{id} {label}")?;
        }
        output.as_file().sync_all()?;
        output.persist(path).context("publish iroh allowlist")?;
        Ok(())
    }
}

fn validate_label(label: &str) -> Result<()> {
    ensure!(
        !label.trim().is_empty() && !label.chars().any(char::is_control),
        "label must be nonempty and contain no control characters"
    );
    Ok(())
}
