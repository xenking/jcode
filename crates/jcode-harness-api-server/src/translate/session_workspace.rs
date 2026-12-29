mod access;
mod git;
mod replace;
#[cfg(test)]
mod tests;

use super::{ApiEvent, BridgeState, ErrorCode, Outbound, ServerFrame, Value};
use access::{Grant, Permission};
use git::Checkout;
use jcode_harness_api::{ApiRequest, SESSION_FILE_REPLACE, SESSION_GIT_HEAD};
use std::sync::OnceLock;

#[derive(Default)]
struct Grants {
    git: Option<Checkout>,
    edit: Option<Grant>,
}

impl Grants {
    fn configured() -> &'static Self {
        fn available<T>(name: &str, result: anyhow::Result<Option<T>>) -> Option<T> {
            match result {
                Ok(value) => value,
                Err(error) => {
                    diag!("Workspace {name} disabled: {error}");
                    None
                }
            }
        }
        static GRANTS: OnceLock<Grants> = OnceLock::new();
        GRANTS.get_or_init(|| Grants {
            git: available(
                "Git",
                Grant::configured(Permission::Git)
                    .and_then(|grant| grant.map(Checkout::open).transpose()),
            ),
            edit: available("editing", Grant::configured(Permission::Edit)),
        })
    }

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
                grant.authorize(attached).map_err(|_| denied)?;
                replace::verify_or_replace(
                    grant.root(),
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
    pub(crate) fn workspace_capabilities(caps: &mut Vec<String>) {
        let grants = Grants::configured();
        if grants.git.is_some() {
            caps.push(SESSION_GIT_HEAD.into());
        }
        if grants.edit.is_some() {
            caps.push(SESSION_FILE_REPLACE.into());
        }
    }

    pub(super) fn session_workspace_request(&self, id: u64, request: &Value) -> Vec<Outbound> {
        let Some(attached) = self
            .session_id
            .as_deref()
            .filter(|_| self.pending_attach_id.is_none())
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
        match Grants::configured().handle(attached, parsed) {
            Ok(event) => vec![Outbound::Reply(ServerFrame::reply(id, event))],
            Err((code, why)) => Self::error_reply(id, code, why),
        }
    }
}
