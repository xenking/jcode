//! Publish a whole checked projection, never a mixture of old and new files.

use super::{
    Refusal,
    projection::{InstallRequest, Receipt},
    root::{Root, stage_name},
};
use jcode_sys::{exists_at_nofollow, mkdirat, renameat_exchange, renameat_noreplace};
use std::io;

mod manifest;
pub(super) mod prune;
mod tree;

use manifest::{Manifest, modified};
use tree::{SkillTree, internal, write_stage};

pub(super) fn install(
    root: &Root,
    request: &InstallRequest,
    recorded: Option<&Receipt>,
    recheck: impl FnOnce() -> Result<(), Refusal>,
) -> Result<(), Refusal> {
    let wanted = &request.receipt;
    let scoped = wanted.scope.rig().is_some();
    let name =
        tree::c_name(&wanted.name).map_err(|_| Refusal::Invalid("invalid skill name".into()))?;
    if scoped
        && let Some(legacy) = SkillTree::open(root, tree::LEGACY, false)?
        && exists_at_nofollow(legacy.skills(), &name)
            .map_err(|error| internal("inspect legacy skills", error))?
    {
        return Err(modified(
            &wanted.name,
            "a higher-precedence .jcode skill already exists",
        ));
    }

    let folder = if scoped {
        tree::PROJECTED
    } else {
        tree::LEGACY
    };
    let tree = SkillTree::open(root, folder, true)?
        .ok_or_else(|| Refusal::Internal("skill directory disappeared during install".into()))?;
    let existing = tree
        .open_skill(&name)
        .map_err(|_| modified(&wanted.name, "not a plain directory"))?;
    let previous = if let Some(dir) = &existing {
        let invalid = || modified(&wanted.name, "not a managed skill or unreadable manifest");
        let previous = if scoped {
            Manifest::from_receipt(recorded.cloned().ok_or_else(invalid)?)
        } else {
            Manifest::load_legacy(dir)
        }
        .map_err(|_| invalid())?;
        if !scoped && !previous.belongs_to_install(wanted) {
            return Err(modified(&wanted.name, "managed by another scope or name"));
        }
        if !previous.clean(dir) {
            return Err(modified(
                &wanted.name,
                "files or layout changed after install",
            ));
        }
        if previous.is_exact(wanted) {
            return Ok(());
        }
        if !scoped {
            return Err(Refusal::Conflict("a different legacy projection is installed; a rig-scoped grant is required for updates".into()));
        }
        Some(previous)
    } else {
        if recorded.is_some() {
            return Err(modified(
                &wanted.name,
                "the managed skill directory is missing",
            ));
        }
        None
    };

    let stage =
        stage_name(".rig-skill-stage-").map_err(|error| internal("prepare skill stage", error))?;
    let staged = Manifest::from_receipt(wanted.clone())
        .map_err(|error| internal("prepare skill manifest", error))?;
    mkdirat(tree.base(), &stage, 0o700)
        .map_err(|error| internal("create the staging directory", error))?;
    let mut cleanup = Some(&staged);
    let publish = (|| {
        write_stage(tree.base(), &stage, request, manifest::RECEIPT)
            .map_err(|error| internal("stage the skill", error))?;
        recheck()?;
        tree.recheck(root, folder)?;
        if let (Some(previous), Some(existing)) = (&previous, &existing) {
            if !previous.matches_at(tree.skills(), &name, existing) {
                return Err(modified(&wanted.name, "changed during install"));
            }
            renameat_exchange(tree.base(), &stage, tree.skills(), &name)
                .map_err(|error| internal("exchange the skill directory", error))?;
            cleanup = None;
            if !previous.matches_at(tree.base(), &stage, existing) {
                renameat_exchange(tree.base(), &stage, tree.skills(), &name)
                    .map_err(|error| internal("restore the original skill directory", error))?;
                cleanup = Some(&staged);
                return Err(modified(
                    &wanted.name,
                    "changed while exchanging skill directories",
                ));
            }
            cleanup = Some(previous);
        } else {
            renameat_noreplace(tree.base(), &stage, tree.skills(), &name).map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    modified(&wanted.name, "appeared during install")
                } else {
                    internal("publish the skill", error)
                }
            })?;
            cleanup = None;
        }
        tree.sync()
    })();
    if let Some(manifest) = cleanup {
        manifest.discard(tree.base(), &stage);
    }
    publish
}
