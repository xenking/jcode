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
use jcode_sys::renameat_noreplace;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRequest {
    v: u32,
    #[serde(rename = "id")]
    _id: u64,
    req: String,
    #[serde(alias = "rig")]
    rig_id: String,
    #[serde(alias = "seat")]
    seat_id: String,
    #[serde(alias = "generation")]
    seat_generation: String,
    #[serde(alias = "working_dir")]
    target_cwd: PathBuf,
    active_skill_names: Vec<String>,
    #[serde(default)]
    operation_id: Option<String>,
}

pub(in crate::remote::rig_skill) struct Request {
    pub(in crate::remote::rig_skill) scope: Scope,
    pub(in crate::remote::rig_skill) target_cwd: PathBuf,
    pub(in crate::remote::rig_skill) operation_id: Option<String>,
    active: BTreeSet<String>,
}

impl Request {
    pub(in crate::remote::rig_skill) fn parse(frame: &[u8]) -> Result<Self, Refusal> {
        let wire: WireRequest = serde_json::from_slice(frame)
            .map_err(|error| Refusal::Invalid(format!("malformed prune request: {error}")))?;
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

#[derive(Default, Serialize)]
pub(in crate::remote::rig_skill) struct Outcome {
    removed: Vec<String>,
    skipped_modified: Vec<String>,
    unchanged: Vec<String>,
}

impl Outcome {
    pub(in crate::remote::rig_skill) fn managed_changed(&self) -> bool {
        !self.removed.is_empty()
    }
}

pub(in crate::remote::rig_skill) fn prune(
    root: &Root,
    request: &Request,
    managed: &mut ManagedSkills,
    recheck: impl Fn() -> Result<(), Refusal>,
) -> Result<Outcome, Refusal> {
    let mut result = Outcome::default();
    let tree = SkillTree::open(root, tree::PROJECTED, false)?;
    for name in managed.names(&request.scope) {
        if request.active.contains(&name.to_ascii_lowercase()) {
            result.unchanged.push(name);
            continue;
        }
        let entry = tree::c_name(&name);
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
        let manifest = Manifest::from_receipt(receipt.clone());
        recheck()?;
        tree.recheck(root, tree::PROJECTED)?;
        if !manifest.matches_at(tree.skills(), &entry, &dir) {
            result.skipped_modified.push(name);
            continue;
        }
        let tomb = stage_name(".rig-skill-prune-");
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
