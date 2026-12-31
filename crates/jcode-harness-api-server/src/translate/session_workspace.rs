mod access;
mod git;
mod replace;
#[cfg(test)]
mod tests;

use super::{ApiEvent, BridgeState, ErrorCode, Outbound, ServerFrame, Value};
use access::{Grant, Permission};
use git::Checkout;
use jcode_harness_api::{
    ApiRequest, SESSION_FILE_REPLACE, SESSION_GIT_HEAD, SESSION_GIT_INDEX, SESSION_GIT_VIEW,
};
use std::path::Path;
use std::sync::OnceLock;

struct Grants {
    git: Option<Checkout>,
    edit: Option<Grant>,
}

fn available<T>(name: &str, result: anyhow::Result<Option<T>>) -> Option<T> {
    match result {
        Ok(value) => value,
        Err(error) => {
            diag!("Workspace {name} disabled: {error}");
            None
        }
    }
}

fn configured() -> &'static Grants {
    static GRANTS: OnceLock<Grants> = OnceLock::new();
    GRANTS.get_or_init(|| Grants {
        git: available(
            "Git",
            Grant::configured(Permission::Git).and_then(|grant| {
                let mode = jcode_env::var_os("JCODE_HARNESS_GIT_MODE");
                grant
                    .map(|g| Checkout::open(g, mode.as_deref().and_then(|v| v.to_str())))
                    .transpose()
            }),
        ),
        edit: available("editing", Grant::configured(Permission::Edit)),
    })
}

pub(super) struct OwnerWorkspace(Option<Box<Grants>>);

impl std::fmt::Debug for OwnerWorkspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OwnerWorkspace")
    }
}

impl OwnerWorkspace {
    pub(super) fn for_transport(mode: crate::BridgeMode) -> Option<Self> {
        if mode != crate::BridgeMode::OwnerDevice
            || [
                "JCODE_HARNESS_EDIT_SESSION",
                "JCODE_HARNESS_EDIT_ROOT",
                "JCODE_HARNESS_GIT_SESSION",
                "JCODE_HARNESS_GIT_ROOT",
                "JCODE_HARNESS_GIT_MODE",
            ]
            .iter()
            .any(|key| jcode_env::var_os(key).is_some())
        {
            return None;
        }
        Some(Self(None))
    }

    pub(super) fn reset(&mut self) {
        self.0 = None;
    }

    fn grants(&mut self, id: &str, cwd: &str) -> Option<&Grants> {
        let home = BridgeState::jcode_home()?;
        let path = Path::new(cwd);
        if path.starts_with(&home) || home.starts_with(path) {
            return None;
        }
        if self.0.is_none() {
            let grant = |kind| Grant::bound(kind, &home, id.to_owned(), path.to_owned());
            let edit = available("editing", grant(Permission::Edit).map(Some));
            let git = available(
                "Git",
                grant(Permission::Git)
                    .and_then(|g| Checkout::open(g, Some("index")))
                    .map(Some),
            );
            self.0 = Some(Box::new(Grants { git, edit }));
        }
        self.0.as_deref()
    }
}

impl Grants {
    fn handle(
        &self,
        attached: &str,
        request: ApiRequest,
    ) -> Result<ApiEvent, (ErrorCode, &'static str)> {
        let denied = (
            ErrorCode::PermissionDenied,
            "Workspace operation not granted for this attachment",
        );
        match request {
            ApiRequest::SessionGit { session_id, action } if session_id == attached => {
                if !action.is_valid() {
                    return Err((ErrorCode::InvalidRequest, "Invalid Git request"));
                }
                let git = self.git.as_ref().ok_or(denied)?;
                if !git.allows(attached, action.mutates_index()) {
                    return Err(denied);
                }
                let result = git.execute(attached, &action).map_err(|_| {
                    (
                        ErrorCode::InvalidRequest,
                        "Checkout unavailable or changed. Refresh Git before continuing.",
                    )
                })?;
                Ok(ApiEvent::SessionGit { session_id, result })
            }
            ApiRequest::SessionGitHead { session_id } if session_id == attached => self
                .git
                .as_ref()
                .ok_or(denied)?
                .snapshot(attached)
                .map_err(|_| denied),
            ApiRequest::ReplaceSessionFile {
                session_id,
                path,
                expected_sha256,
                content,
            } if session_id == attached => {
                let grant = self.edit.as_ref().ok_or(denied)?;
                let root = grant.edit_root(attached).map_err(|_| denied)?;
                replace::verify_or_replace(
                    &root,
                    &path,
                    &expected_sha256,
                    content.as_deref(),
                    || grant.authorize(attached),
                )
                .map_err(|_| {
                    (
                        ErrorCode::InvalidRequest,
                        "File unavailable or changed. Reopen before saving.",
                    )
                })?;
                Ok(ApiEvent::Ok)
            }
            _ => Err(denied),
        }
    }
}

impl BridgeState {
    pub(crate) fn workspace_capabilities(&self, caps: &mut Vec<String>) {
        if self.owner_workspace.is_some() {
            caps.extend(
                [
                    SESSION_GIT_HEAD,
                    SESSION_GIT_VIEW,
                    SESSION_GIT_INDEX,
                    SESSION_FILE_REPLACE,
                ]
                .map(String::from),
            );
            return;
        }
        let grants = configured();
        if let Some(git) = &grants.git {
            git.capabilities(caps);
        }
        if grants.edit.is_some() {
            caps.push(SESSION_FILE_REPLACE.into());
        }
    }

    pub(super) fn session_workspace_request(&mut self, id: u64, request: &Value) -> Vec<Outbound> {
        let Some(attached) = self
            .session_id
            .as_deref()
            .filter(|id| !id.is_empty() && Some(*id) == request["session_id"].as_str())
            .filter(|id| self.confirmed_attachment(id))
        else {
            return Self::error_reply(
                id,
                ErrorCode::UnknownSession,
                "A confirmed attachment is required",
            );
        };
        let Ok(parsed) = serde_json::from_value::<ApiRequest>(request.clone()) else {
            return Self::error_reply(id, ErrorCode::InvalidRequest, "Invalid workspace request");
        };
        let grants = match &mut self.owner_workspace {
            None => configured(),
            Some(owner) => {
                let Some(grants) = self
                    .session_dirs
                    .get(attached)
                    .and_then(|cwd| owner.grants(attached, cwd))
                else {
                    return Self::error_reply(
                        id,
                        ErrorCode::PermissionDenied,
                        "Workspace unavailable for this attachment",
                    );
                };
                grants
            }
        };
        match grants.handle(attached, parsed) {
            Ok(event) => vec![Outbound::Reply(ServerFrame::reply(id, event))],
            Err((code, why)) => Self::error_reply(id, code, why),
        }
    }
}
