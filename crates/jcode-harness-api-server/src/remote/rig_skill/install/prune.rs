//! Remove only exact, stale managed projections, never a recursive user tree.

use super::{
    manifest::Manifest,
    tree::{self, SkillTree, internal},
};
use crate::remote::rig_skill::{
    Refusal,
    managed::{MAX_SKILLS, ManagedSkills},
    projection::check_name,
    root::{Root, stage_name},
    scope::Scope,
};
use jcode_harness_api::rig_projection::{PruneRigSkills, PruneRigSkillsReceipt};
use jcode_sys::renameat_noreplace;
use serde::Serialize;
use std::{collections::BTreeSet, path::PathBuf};

pub(in crate::remote::rig_skill) struct Request {
    pub(in crate::remote::rig_skill) scope: Scope,
    pub(in crate::remote::rig_skill) target_cwd: PathBuf,
    pub(in crate::remote::rig_skill) operation_id: Option<String>,
    active: BTreeSet<String>,
}

impl Request {
    pub(in crate::remote::rig_skill) fn parse(frame: &[u8]) -> Result<Self, Refusal> {
        let wire: PruneRigSkills = serde_json::from_slice(frame)
            .map_err(|_| Refusal::Invalid("malformed prune request".into()))?;
        if wire.v != jcode_harness_api::API_VERSION_MAJOR
            || wire.req != super::super::PRUNE_REQUEST
            || !wire.target_cwd.is_absolute()
        {
            return Err(Refusal::Invalid(
                "invalid prune request envelope or target_cwd".into(),
            ));
        }
        let scope = Scope::new(Some(wire.rig_id), wire.seat_id, wire.seat_generation);
        scope.validate(wire.operation_id.as_deref())?;
        if wire.active_skill_names.len() > MAX_SKILLS {
            return Err(Refusal::Invalid("too many active_skill_names".into()));
        }
        let mut active = BTreeSet::new();
        for name in wire.active_skill_names {
            check_name(&name).map_err(Refusal::Invalid)?;
            if !active.insert(name.to_ascii_lowercase()) {
                return Err(Refusal::Invalid("duplicate active skill name".into()));
            }
        }
        Ok(Self {
            scope,
            target_cwd: wire.target_cwd,
            operation_id: wire.operation_id,
            active,
        })
    }

    pub(in crate::remote::rig_skill) fn digest_inputs(&self) -> impl Serialize + '_ {
        &self.active
    }
}

pub(in crate::remote::rig_skill) fn prune(
    root: &Root,
    request: &Request,
    managed: &mut ManagedSkills,
    recheck: impl Fn() -> Result<(), Refusal>,
) -> Result<PruneRigSkillsReceipt, Refusal> {
    let mut result = PruneRigSkillsReceipt::default();
    let tree = SkillTree::open(root, tree::PROJECTED, false)?;
    for name in managed.names(&request.scope) {
        if request.active.contains(&name.to_ascii_lowercase()) {
            result.unchanged.push(name);
            continue;
        }
        let entry =
            tree::c_name(&name).map_err(|error| internal("validate managed skill name", error))?;
        let Some(tree) = &tree else {
            result.skipped_modified.push(name);
            continue;
        };
        let Ok(Some(dir)) = tree.open_skill(&entry) else {
            result.skipped_modified.push(name);
            continue;
        };
        let Some(receipt) = managed.get(&request.scope, &name) else {
            continue;
        };
        let manifest = Manifest::from_receipt(receipt.clone())
            .map_err(|error| internal("prepare managed skill manifest", error))?;
        recheck()?;
        tree.recheck(root, tree::PROJECTED)?;
        if !manifest.matches_at(tree.skills(), &entry, &dir) {
            result.skipped_modified.push(name);
            continue;
        }
        let tomb = stage_name(".rig-skill-prune-")
            .map_err(|error| internal("prepare prune stage", error))?;
        renameat_noreplace(tree.skills(), &entry, tree.base(), &tomb)
            .map_err(|error| internal("detach stale skill", error))?;
        if !manifest.matches_at(tree.base(), &tomb, &dir) {
            renameat_noreplace(tree.base(), &tomb, tree.skills(), &entry)
                .map_err(|error| internal("restore detached skill", error))?;
            result.skipped_modified.push(name);
            continue;
        }
        tree.sync()?;
        manifest.discard(tree.base(), &tomb);
        managed.forget(&request.scope, &name);
        result.removed.push(name);
    }
    Ok(result)
}
