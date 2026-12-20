//! Authorized filesystem handlers. A lock covers both filesystem effects and receipt publication.

use super::{
    INSTALL_REQUEST, PRUNE_REQUEST, Refusal, RigSkillAccess,
    grants::Mutation,
    guidance, guidance_file,
    install::{self, prune},
    managed::ManagedSkills,
    projection, receipts,
    root::Root,
    scope::Scope,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::path::Path;

pub(super) fn install(access: &RigSkillAccess, frame: Value) -> Result<Value, Refusal> {
    let request = projection::parse(frame)?;
    let scope = &request.receipt.scope;
    let mutation = Authorized::new(access, Mutation::Skill, scope, &request.working_dir)?;
    mutation.run(
        request.operation_id.as_deref(),
        INSTALL_REQUEST,
        &request.receipt,
        |root, managed| {
            let previous = managed.before_install(scope, &request.receipt.name)?;
            install::install(root, &request, previous, || mutation.recheck()).map_err(|error| {
                match error {
                    Refusal::SkillConflict(message) if scope.rig().is_none() => {
                        Refusal::Conflict(message)
                    }
                    error => error,
                }
            })?;
            let changed = managed.record(request.receipt.clone());
            Ok((to_value(&request.receipt)?, changed))
        },
    )
}

pub(super) fn merge(access: &RigSkillAccess, bytes: &[u8]) -> Result<Value, Refusal> {
    let request = guidance::MergeRequest::parse(bytes)?;
    let scope = request.scope();
    let mutation = Authorized::new(access, Mutation::Guidance, &scope, &request.working_dir)?;
    mutation.run(
        request.operation_id.as_deref(),
        guidance::REQUEST,
        request.digest_inputs(),
        |root, _| {
            let sha256 = guidance_file::merge(root, &request, || mutation.recheck())?;
            Ok((
                json!({"seat": scope.seat(), "generation": scope.generation(), "sha256": sha256}),
                false,
            ))
        },
    )
}

pub(super) fn prune(access: &RigSkillAccess, bytes: &[u8]) -> Result<Value, Refusal> {
    let request = prune::Request::parse(bytes)?;
    let mutation = Authorized::new(access, Mutation::Prune, &request.scope, &request.target_cwd)?;
    mutation.run(
        request.operation_id.as_deref(),
        PRUNE_REQUEST,
        request.digest_inputs(),
        |root, managed| {
            let outcome = prune::prune(root, &request, managed, || mutation.recheck())?;
            Ok((to_value(&outcome)?, outcome.managed_changed()))
        },
    )
}

fn to_value(result: impl Serialize) -> Result<Value, Refusal> {
    serde_json::to_value(result).map_err(|error| {
        Refusal::Internal(format!("could not serialize operation result: {error}"))
    })
}

struct Authorized<'a> {
    access: &'a RigSkillAccess,
    kind: Mutation,
    scope: &'a Scope,
    path: &'a Path,
    root: Root,
}

impl<'a> Authorized<'a> {
    fn new(
        access: &'a RigSkillAccess,
        kind: Mutation,
        scope: &'a Scope,
        path: &'a Path,
    ) -> Result<Self, Refusal> {
        let root = access.authorize(kind, scope, path)?;
        root.lock()?;
        Ok(Self {
            access,
            kind,
            scope,
            path,
            root,
        })
    }

    fn recheck(&self) -> Result<(), Refusal> {
        if !self
            .root
            .same_directory(&self.access.authorize(self.kind, self.scope, self.path)?)
        {
            return Err(Refusal::Denied(
                "working_dir changed during mutation".into(),
            ));
        }
        Ok(())
    }

    fn run(
        &self,
        id: Option<&str>,
        kind: &str,
        input: impl Serialize,
        mutate: impl FnOnce(&Root, &mut ManagedSkills) -> Result<(Value, bool), Refusal>,
    ) -> Result<Value, Refusal> {
        self.recheck()?;
        receipts::run(&self.root, self.scope, id, kind, input, |managed| {
            mutate(&self.root, managed)
        })
    }
}
