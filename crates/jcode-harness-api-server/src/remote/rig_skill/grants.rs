//! Authorize a mutation against freshly loaded daemon grants.

use super::{Refusal, scope::Scope};
use anyhow::Result;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use super::root::Root;

/// An authenticated peer's permission for one seat and exact root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RigSkillGrant {
    peer: String,
    seat: String,
    scope: GrantScope,
    root: PathBuf,
    allow_agents_merge: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum GrantScope {
    Generation {
        rig_id: Option<String>,
        generation: String,
    },
    Seat {
        rig_id: String,
    },
}

impl RigSkillGrant {
    /// Grant one generation. `peer` must match the transport's canonical identity.
    pub fn new(peer: String, seat: String, generation: String, root: PathBuf) -> Self {
        Self {
            peer,
            seat,
            scope: GrantScope::Generation {
                rig_id: None,
                generation,
            },
            root,
            allow_agents_merge: false,
        }
    }

    /// Grant all generations of this exact rig and seat at this root.
    /// `peer` must match the transport's canonical identity.
    pub fn new_seat_scoped(peer: String, rig_id: String, seat: String, root: PathBuf) -> Self {
        Self {
            peer,
            seat,
            scope: GrantScope::Seat { rig_id },
            root,
            allow_agents_merge: false,
        }
    }

    /// Bind this grant to one rig. A legacy grant authorizes only unscoped requests.
    pub fn with_rig(mut self, rig_id: String) -> Self {
        match &mut self.scope {
            GrantScope::Generation {
                rig_id: current, ..
            } => *current = Some(rig_id),
            GrantScope::Seat { rig_id: current } => *current = rig_id,
        }
        self
    }

    /// Explicitly permit updates to the OpenRig-managed block in root `AGENTS.md`.
    pub fn with_agents_merge(mut self) -> Self {
        self.allow_agents_merge = true;
        self
    }

    fn rig_id(&self) -> Option<&str> {
        match &self.scope {
            GrantScope::Generation { rig_id, .. } => rig_id.as_deref(),
            GrantScope::Seat { rig_id } => Some(rig_id),
        }
    }

    #[cfg(unix)]
    fn matches_generation(&self, requested: &str) -> bool {
        match &self.scope {
            GrantScope::Generation { generation, .. } => generation == requested,
            GrantScope::Seat { .. } => true,
        }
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
            grants.any(|grant| grant.rig_id().is_some()),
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
            grant.peer == self.peer && scope.matches_tenant(grant.rig_id(), &grant.seat)
        };
        let exact = |grant: &RigSkillGrant| {
            same_tenant(grant)
                && grant.matches_generation(scope.generation())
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
