//! Authorize a mutation against freshly loaded daemon grants.

use super::{Refusal, scope::Scope};
use anyhow::Result;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use super::root::Root;

/// An authenticated peer's permission for exactly one seat, generation and root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RigSkillGrant {
    peer: String,
    rig_id: Option<String>,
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
            rig_id: None,
            seat,
            generation,
            root,
            allow_agents_merge: false,
        }
    }

    /// Bind this grant to one rig. A legacy grant authorizes only unscoped requests.
    pub fn with_rig(mut self, rig_id: String) -> Self {
        self.rig_id = Some(rig_id);
        self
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
    Prune,
}

impl RigSkillAccess {
    /// `peer` is the transport-authenticated identity of the connection.
    pub fn new(peer: String, grants: RigSkillGrantSource) -> Self {
        Self { peer, grants }
    }

    pub(super) fn offered_mutations(&self) -> (bool, bool) {
        let Ok(grants) = (self.grants)() else {
            return (false, false);
        };
        let mut grants = grants.iter().filter(|grant| grant.peer == self.peer);
        (
            grants.clone().any(|grant| grant.allow_agents_merge),
            grants.any(|grant| grant.rig_id.is_some()),
        )
    }

    #[cfg(unix)]
    pub(super) fn authorize(
        &self,
        mutation: Mutation,
        scope: &Scope,
        path: &Path,
    ) -> Result<Root, Refusal> {
        let grants =
            (self.grants)().map_err(|_| Refusal::Denied("OpenRig grants are unreadable".into()))?;
        let same_tenant = |grant: &RigSkillGrant| {
            grant.peer == self.peer && scope.matches_tenant(grant.rig_id.as_deref(), &grant.seat)
        };
        let exact = |grant: &RigSkillGrant| {
            same_tenant(grant)
                && scope.generation() == grant.generation
                && grant.root.as_os_str() == path.as_os_str()
        };
        let mut matching = grants.iter().filter(|grant| exact(grant));
        let grant = matching
            .next()
            .ok_or_else(|| Refusal::Denied("no OpenRig grant matches this scope".into()))?;
        let strict = scope.rig().is_some() || mutation != Mutation::Skill;
        if (mutation == Mutation::Guidance && !grant.allow_agents_merge)
            || (strict && matching.next().is_some())
            || path == Path::new("/")
        {
            return Err(Refusal::Denied(
                "mutation requires one explicit grant for a non-system root".into(),
            ));
        }
        let root = Root::open(path)?;
        for other in &grants {
            let competing = if strict {
                !exact(other)
            } else {
                !same_tenant(other)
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
