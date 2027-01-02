//! Only the CLI's verified local listener can inspect a project. The standalone
//! bridge, SSH, Iroh, and owner-device stdio do not acquire a process launcher.
use crate::{BridgeMode, translate::BridgeState};
use jcode_harness_api::{
    ApiEvent, ApiRequest, ClientFrame, ErrorCode, ServerFrame,
    desktop_control::LOCAL_SESSION_DAEMON_PREFIX,
    project_mcp::{Action, CAPABILITY, Catalog},
};
use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::OnceLock,
};

pub type Reply<'a> = Pin<Box<dyn Future<Output = Result<Catalog, &'static str>> + Send + 'a>>;

/// A private catalog for one confirmed attachment. Dropping a pending
/// operation on disconnect must cancel server I/O.
pub trait ProjectMcp: Send {
    fn apply<'a>(&'a mut self, root: &'a Path, action: Action) -> Reply<'a>;
}

type Factory = fn() -> Box<dyn ProjectMcp>;
static INSTALLED: OnceLock<Factory> = OnceLock::new();

pub fn install(create: Factory) {
    INSTALLED.get_or_init(|| create);
}

pub(crate) struct ProjectRoot {
    pub dir: PathBuf,
    pub authorized: Box<dyn Fn(&str) -> bool + Send>,
}

impl ProjectRoot {
    fn current(&self, state: &BridgeState, id: &str) -> bool {
        state.project_mcp_matches(id, &self.dir) && (self.authorized)(id)
    }
}

struct Session {
    id: String,
    root: ProjectRoot,
    catalog: Box<dyn ProjectMcp>,
}

type Pending = Pin<Box<dyn Future<Output = (Session, ServerFrame)> + Send>>;

#[derive(Default)]
pub(crate) struct Connection {
    create: Option<Factory>,
    session: Option<Session>,
    pending: Option<Pending>,
}

fn error(id: u64, code: ErrorCode, message: &str) -> ServerFrame {
    ServerFrame::reply(
        id,
        ApiEvent::Error {
            code,
            message: message.to_owned(),
        },
    )
}

impl Connection {
    pub fn new(mode: BridgeMode, caps: &mut Vec<String>) -> Self {
        Self::with_factory(mode, caps, INSTALLED.get().copied())
    }

    pub(crate) fn with_factory(
        mode: BridgeMode,
        caps: &mut Vec<String>,
        factory: Option<Factory>,
    ) -> Self {
        let create = factory.filter(|_| {
            mode == BridgeMode::LocalSocket
                && caps
                    .iter()
                    .any(|cap| cap.starts_with(LOCAL_SESSION_DAEMON_PREFIX))
        });
        if create.is_some() {
            caps.push(CAPABILITY.into());
        }
        Self {
            create,
            ..Default::default()
        }
    }

    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub fn start(
        &mut self,
        state: &BridgeState,
        request: serde_json::Value,
    ) -> Result<(), Box<ServerFrame>> {
        let id = request["id"].as_u64().unwrap_or(0);
        let fail = |code, message| Box::new(error(id, code, message));
        let Some(create) = self.create else {
            return Err(fail(
                ErrorCode::PermissionDenied,
                "Project servers require a verified local connection.",
            ));
        };
        if self.busy() {
            return Err(fail(
                ErrorCode::InvalidRequest,
                "Wait for the current MCP operation.",
            ));
        }
        let Ok(ClientFrame {
            request: ApiRequest::ProjectMcp { session_id, action },
            ..
        }) = serde_json::from_value(request)
        else {
            return Err(fail(
                ErrorCode::InvalidRequest,
                "Invalid project server request.",
            ));
        };
        let denied = || {
            fail(
                ErrorCode::PermissionDenied,
                "Reopen servers in an unrestricted local project.",
            )
        };
        let mut session = match action {
            Action::List => Session {
                id: session_id.clone(),
                root: state.project_mcp_root(&session_id).ok_or_else(denied)?,
                catalog: create(),
            },
            _ => self
                .session
                .take()
                .filter(|s| s.id == session_id && s.root.current(state, &session_id))
                .ok_or_else(denied)?,
        };
        self.pending = Some(Box::pin(async move {
            let result = session.catalog.apply(&session.root.dir, action).await;
            let reply = match result {
                Ok(catalog) => ServerFrame::reply(
                    id,
                    ApiEvent::ProjectMcp {
                        session_id,
                        catalog,
                    },
                ),
                Err(message) => error(id, ErrorCode::InvalidRequest, message),
            };
            (session, reply)
        }));
        Ok(())
    }

    pub async fn next(&mut self, state: &BridgeState) -> ServerFrame {
        let Some(work) = self.pending.as_mut() else {
            return std::future::pending().await;
        };
        let (session, reply) = work.await;
        self.pending = None;
        if !session.root.current(state, &session.id) {
            return error(
                reply.reply_to.unwrap_or(0),
                ErrorCode::PermissionDenied,
                "The active project changed.",
            );
        }
        self.session = Some(session);
        reply
    }
}
