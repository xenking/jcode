use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use jcode_federation_types::{
    DaemonId, Digest, OpId,
    governance::{MissionKey, payload_digest},
};
use serde::{Deserialize, Serialize};

/// Only listeners can authenticate a credential. This type has no owner role.
#[derive(Clone, Copy)]
pub enum Credential {
    Iroh(DaemonId),
    Local(OpId),
}

pub(super) struct Principal {
    pub(super) service: MissionKey,
    scopes: BTreeSet<MissionKey>,
    transcripts: BTreeSet<MissionKey>,
}

impl Principal {
    pub(super) fn allows(&self, mission: &MissionKey) -> bool {
        self.scopes.contains(mission)
    }

    /// Reading a transcript is a separate permission from status scope.
    pub(super) fn transcript_allows(&self, mission: &MissionKey) -> bool {
        self.transcripts.contains(mission)
    }
}

/// Host policy only. The native swarm target never appears on the wire.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Enrollment {
    services: BTreeMap<MissionKey, BTreeSet<MissionKey>>,
    /// Missions for which a service may read seat transcripts. Off by default.
    #[serde(default)]
    transcripts: BTreeMap<MissionKey, BTreeSet<MissionKey>>,
    remote: BTreeMap<DaemonId, MissionKey>,
    local: BTreeMap<Digest, MissionKey>,
    bindings: BTreeMap<MissionKey, String>,
}

pub(super) fn path(dir: &Path) -> PathBuf {
    dir.join("enrollment.json")
}

impl Enrollment {
    pub(super) fn load(dir: &Path) -> Result<Self> {
        let path = path(dir);
        let policy: Self = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("parse governance enrollment")?,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error).context("read governance enrollment"),
        };
        let mut targets = BTreeSet::new();
        for target in policy.bindings.values() {
            ensure!(!target.is_empty(), "empty runtime swarm binding");
            ensure!(
                targets.insert(target),
                "a runtime swarm cannot belong to two missions"
            );
        }
        Ok(policy)
    }

    pub(super) fn authenticate(&self, credential: Credential) -> Result<Option<Principal>> {
        let service = match credential {
            Credential::Iroh(daemon) => self.remote.get(&daemon),
            Credential::Local(token) => self.local.get(&payload_digest(&token)?),
        };
        Ok(service.and_then(|service| {
            self.services.get(service).map(|scopes| Principal {
                service: service.clone(),
                scopes: scopes.clone(),
                transcripts: self
                    .transcripts
                    .get(service)
                    .cloned()
                    .unwrap_or_else(BTreeSet::new),
            })
        }))
    }

    pub(super) fn target(&self, mission: &MissionKey) -> Option<&str> {
        self.bindings.get(mission).map(String::as_str)
    }

    pub(super) fn native_targets(&self) -> impl Iterator<Item = &str> {
        self.bindings.values().map(String::as_str)
    }
}

/// Register a credential or replace the service's exact mission scopes and
/// transcript grants. Native swarm bindings are immutable once published.
/// There is no client API for enrolling, changing scope, or binding a native
/// swarm.
pub fn enroll(
    home: &Path,
    credential: Credential,
    service: MissionKey,
    scopes: BTreeSet<MissionKey>,
    transcripts: BTreeSet<MissionKey>,
    bindings: BTreeMap<MissionKey, String>,
) -> Result<()> {
    ensure!(
        !scopes.is_empty(),
        "a governance service needs at least one scope"
    );
    for mission in &transcripts {
        ensure!(
            scopes.contains(mission),
            "transcript permission is outside this enrollment's scopes"
        );
    }
    let dir = home.join("governance");
    fs::create_dir_all(&dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("enrollment.lock"))?;
    lock.lock()?;
    let mut policy = Enrollment::load(&dir)?;
    for (mission, target) in bindings {
        ensure!(
            scopes.contains(&mission),
            "binding is outside this enrollment's scopes"
        );
        ensure!(!target.is_empty(), "empty runtime swarm binding");
        ensure!(
            policy
                .bindings
                .iter()
                .all(|(key, value)| (key == &mission) == (value == &target)),
            "a mission binding cannot replace an existing binding or claim another mission's swarm"
        );
        policy.bindings.insert(mission, target);
    }
    match credential {
        Credential::Iroh(daemon) => {
            policy.remote.insert(daemon, service.clone());
        }
        Credential::Local(token) => {
            policy
                .local
                .insert(payload_digest(&token)?, service.clone());
        }
    }
    policy.services.insert(service.clone(), scopes);
    policy.transcripts.insert(service, transcripts);
    crate::storage::write_json_secret(&path(&dir), &policy)
}
