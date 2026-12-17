//! A network listener beside the local socket, such as iroh. It carries the
//! Harness API and daemon federation, and runs only while this daemon owns
//! its socket.

#[path = "../federation/mod.rs"]
pub mod federation;

use super::{Server, ServerRuntime, live_turn::LiveTurnSwarmContext};
use anyhow::Result;
use federation::Federation;
use futures::future::BoxFuture;
use std::{path::PathBuf, sync::Arc};

pub(super) type HarnessListener = fn(PathBuf, Arc<Federation>) -> BoxFuture<'static, Result<()>>;

impl Server {
    /// Run an extra network listener only while this daemon owns its socket.
    pub fn with_harness_listener(mut self, listener: HarnessListener) -> Self {
        self.harness_listener = Some(listener);
        self
    }

    pub(super) async fn spawn_harness_listener(
        &self,
        runtime: &ServerRuntime,
        stop_hosted: federation::roster::HostedStop,
    ) {
        self.open_harness_listener(runtime, stop_hosted).await;
        crate::tool::interactive::reconnect_restored_bridges();
    }

    async fn open_harness_listener(
        &self,
        runtime: &ServerRuntime,
        stop_hosted: federation::roster::HostedStop,
    ) {
        let Some(listen) = self.harness_listener else {
            return;
        };
        let handles = &self.handles;
        let swarm = LiveTurnSwarmContext::new(
            &handles.swarm_state.members,
            &handles.swarm_state.swarms_by_id,
            &handles.event_history,
            &handles.event_counter,
            &handles.swarm_event_tx,
        );
        let federation = match crate::storage::jcode_dir()
            .and_then(|home| Federation::open(&home, handles, swarm, stop_hosted))
        {
            Ok(federation) => federation,
            Err(error) => {
                crate::logging::error(&format!("Federation state failed to open: {error:#}"));
                return;
            }
        };
        let socket = self.socket_path.clone();
        runtime
            .spawn_background_task(async move {
                if let Err(error) = listen(socket, federation).await {
                    crate::logging::error(&format!("Harness listener failed: {error:#}"));
                }
            })
            .await;
    }
}
