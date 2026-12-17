use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use jcode_federation_types::{
    Digest, OpId,
    governance::{MissionKey, Receipt, Refusal, SwarmId},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub(super) struct Store {
    dir: PathBuf,
    namespace: OpId,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Claim {
    pub(super) payload: Digest,
    pub(super) receipt: Option<Receipt>,
}

impl Store {
    pub(super) fn open(dir: PathBuf) -> Result<Self> {
        let identity = dir.join("namespace.json");
        let namespace = match read(&identity)? {
            Some(namespace) => namespace,
            None => {
                let namespace = OpId::from_bytes(*uuid::Uuid::new_v4().as_bytes());
                crate::storage::write_json_secret(&identity, &namespace)?;
                namespace
            }
        };
        Ok(Self { dir, namespace })
    }

    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(super) fn mission(&self, swarm: SwarmId) -> Result<Option<MissionKey>> {
        read(&self.swarm_path(swarm))
    }

    pub(super) fn ensure(
        &self,
        service: &MissionKey,
        op: OpId,
        mission: &MissionKey,
    ) -> Result<Result<SwarmId, Refusal>> {
        use jcode_federation_types::governance::derived_id;
        let service = derived_id("service", &[&service.to_string()]);
        let ensure_path = self
            .dir
            .join("ensure")
            .join(service.to_string())
            .join(format!("{op}.json"));
        if let Some(prior) = read::<MissionKey>(&ensure_path)? {
            if &prior != mission {
                return Ok(Err(Refusal::OpConflict));
            }
        } else {
            crate::storage::write_json_secret(&ensure_path, mission)?;
        }
        let swarm = SwarmId(derived_id(
            "swarm",
            &[&self.namespace.to_string(), &mission.to_string()],
        ));
        match self.mission(swarm)? {
            Some(prior) if &prior == mission => {}
            Some(_) => anyhow::bail!("governance swarm ID collision"),
            None => crate::storage::write_json_secret(&self.swarm_path(swarm), mission)?,
        }
        Ok(Ok(swarm))
    }

    pub(super) fn claim(&self, service: &MissionKey, op: OpId) -> Result<Option<Claim>> {
        read(&self.claim_path(service, op))
    }

    pub(super) fn save_claim(&self, service: &MissionKey, op: OpId, claim: &Claim) -> Result<()> {
        crate::storage::write_json_secret(&self.claim_path(service, op), claim)
    }

    fn claim_path(&self, service: &MissionKey, op: OpId) -> PathBuf {
        let service =
            jcode_federation_types::governance::derived_id("service", &[&service.to_string()]);
        self.dir
            .join("submit")
            .join(service.to_string())
            .join(format!("{op}.json"))
    }

    fn swarm_path(&self, swarm: SwarmId) -> PathBuf {
        self.dir.join("swarms").join(format!("{}.json", swarm.0))
    }
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .with_context(|| format!("decode {}", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}
