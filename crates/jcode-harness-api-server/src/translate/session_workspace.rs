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

#[derive(Default)]
struct Grants {
    git: OnceLock<Checkout>,
    edit: OnceLock<Grant>,
}

// Pin successful grants for their lifetime. A new session's record may
// arrive after the first request. A failed bind must not pin a denial.
fn pin<T>(slot: &OnceLock<T>, name: &str, load: impl FnOnce() -> anyhow::Result<Option<T>>) {
    if slot.get().is_none() {
        match load() {
            Ok(Some(value)) => {
                slot.get_or_init(|| value);
            }
            Ok(None) => {}
            Err(error) => diag!("Workspace {name} unavailable: {error}"),
        }
    }
}

fn configured() -> &'static Grants {
    static GRANTS: Grants = Grants {
        git: OnceLock::new(),
        edit: OnceLock::new(),
    };
    pin(&GRANTS.git, "Git", || {
        let mode = jcode_env::var_os("JCODE_HARNESS_GIT_MODE");
        Grant::configured(Permission::Git)?
            .map(|g| Checkout::open(g, mode.as_deref().and_then(|v| v.to_str())))
            .transpose()
    });
    pin(&GRANTS.edit, "editing", || {
        Grant::configured(Permission::Edit)
    });
    &GRANTS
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

    fn grants(
        &mut self,
        home: &Path,
        id: &str,
        cwd: &str,
        request: &ApiRequest,
    ) -> Option<&Grants> {
        let path = Path::new(cwd);
        if path.starts_with(home) || home.starts_with(path) {
            return None;
        }
        let grants = self.0.get_or_insert_with(Box::default);
        let grant = |kind| Grant::bound(kind, home, id.to_owned(), path.to_owned());
        match request {
            ApiRequest::ReplaceSessionFile { .. } => pin(&grants.edit, "editing", || {
                grant(Permission::Edit).map(Some)
            }),
            ApiRequest::SessionGit { .. } | ApiRequest::SessionGitHead { .. } => {
                pin(&grants.git, "Git", || {
                    Checkout::open(grant(Permission::Git)?, Some("index")).map(Some)
                })
            }
            _ => return None,
        }
        Some(grants)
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
                let git = self.git.get().ok_or(denied)?;
                let root = git
                    .authorized_root(attached, action.mutates_index())
                    .map_err(|_| denied)?;
                let result = git.execute(&root, attached, &action).map_err(|_| {
                    (
                        ErrorCode::InvalidRequest,
                        "Checkout unavailable or changed. Refresh Git before continuing.",
                    )
                })?;
                Ok(ApiEvent::SessionGit { session_id, result })
            }
            ApiRequest::SessionGitHead { session_id } if session_id == attached => self
                .git
                .get()
                .ok_or(denied)?
                .snapshot(attached)
                .map_err(|_| denied),
            ApiRequest::ReplaceSessionFile {
                session_id,
                path,
                expected_sha256,
                content,
            } if session_id == attached => {
                let grant = self.edit.get().ok_or(denied)?;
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
    pub(crate) fn project_mcp_root(&self, id: &str) -> Option<crate::project_mcp::ProjectRoot> {
        if !self.confirmed_attachment(id) {
            return None;
        }
        let dir = std::path::PathBuf::from(self.session_dirs.get(id)?);
        let grant = match Grant::bound(
            Permission::ProjectMcp,
            &Self::jcode_home()?,
            id.into(),
            dir.clone(),
        ) {
            Ok(grant) => grant,
            Err(error) => {
                diag!("Project MCP unavailable: {error}");
                return None;
            }
        };
        // Keep the original directory handles so a rename and replacement at
        // the same path cannot inherit the selected server revision.
        Some(crate::project_mcp::ProjectRoot {
            dir,
            authorized: Box::new(move |id| grant.authorize(id).is_ok()),
        })
    }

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
        if let Some(git) = grants.git.get() {
            git.capabilities(caps);
        }
        if grants.edit.get().is_some() {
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
                    .and_then(|cwd| owner.grants(&Self::jcode_home()?, attached, cwd, &parsed))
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
