//! Authorize a mutation against freshly loaded daemon grants.

use super::Refusal;
use anyhow::Result;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use super::root::Root;

/// An authenticated peer's permission for exactly one seat, generation and root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RigSkillGrant {
    peer: String,
    seat: String,
    generation: String,
    root: PathBuf,
    allow_agents_merge: bool,
}

impl RigSkillGrant {
    /// `peer` must be in the same canonical form the transport reports.
    pub fn new(peer: String, seat: String, generation: String, root: PathBuf) -> Self {
        Self {
            peer,
            seat,
            generation,
            root,
            allow_agents_merge: false,
        }
    }

    /// Explicitly permit updates to the OpenRig-managed block in root `AGENTS.md`.
    pub fn with_agents_merge(mut self) -> Self {
        self.allow_agents_merge = true;
        self
    }
}

/// Reads the whole grant list. An error refuses every mutation.
pub type RigSkillGrantSource = Box<dyn Fn() -> Result<Vec<RigSkillGrant>> + Send + Sync>;

/// OpenRig mutation access for one transport-authenticated peer.
pub struct RigSkillAccess {
    peer: String,
    grants: RigSkillGrantSource,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mutation {
    Skill,
    Guidance,
}

impl RigSkillAccess {
    /// `peer` is the transport-authenticated identity of the connection.
    pub fn new(peer: String, grants: RigSkillGrantSource) -> Self {
        Self { peer, grants }
    }

    pub(super) fn offers_guidance(&self) -> bool {
        (self.grants)().is_ok_and(|grants| {
            grants
                .iter()
                .any(|grant| grant.peer == self.peer && grant.allow_agents_merge)
        })
    }

    #[cfg(unix)]
    pub(super) fn authorize(
        &self,
        mutation: Mutation,
        seat: &str,
        generation: &str,
        path: &Path,
    ) -> Result<Root, Refusal> {
        let grants =
            (self.grants)().map_err(|_| Refusal::Denied("OpenRig grants are unreadable".into()))?;
        let same_tenant = |grant: &RigSkillGrant| grant.peer == self.peer && grant.seat == seat;
        let exact = |grant: &RigSkillGrant| {
            same_tenant(grant)
                && grant.generation == generation
                && grant.root.as_os_str() == path.as_os_str()
        };
        let mut matching = grants.iter().filter(|grant| exact(grant));
        let grant = matching
            .next()
            .ok_or_else(|| Refusal::Denied("no OpenRig grant matches this scope".into()))?;
        if mutation == Mutation::Guidance
            && (!grant.allow_agents_merge || matching.next().is_some() || path == Path::new("/"))
        {
            return Err(Refusal::Denied(
                "guidance requires one explicit grant for a non-system root".into(),
            ));
        }
        let root = Root::open(path)?;
        for other in &grants {
            let competing = match mutation {
                Mutation::Skill => !same_tenant(other),
                Mutation::Guidance => !exact(other),
            };
            if competing
                && (other.root.starts_with(path)
                    || path.starts_with(&other.root)
                    || root.overlaps(&Root::open(&other.root)?))
            {
                return Err(Refusal::Denied(
                    "working_dir overlaps another OpenRig grant".into(),
                ));
            }
        }
        Ok(root)
    }
}
