//! A Harness listener beside the local socket, such as iroh. It runs only
//! while this daemon owns its socket.

use super::{Server, ServerRuntime};
use anyhow::Result;
use futures::future::BoxFuture;
use std::path::PathBuf;

pub(super) type HarnessListener = fn(PathBuf) -> BoxFuture<'static, Result<()>>;

impl Server {
    /// Run an extra Harness listener only while this daemon owns its socket.
    pub fn with_harness_listener(mut self, listener: HarnessListener) -> Self {
        self.harness_listener = Some(listener);
        self
    }

    pub(super) async fn spawn_harness_listener(&self, runtime: &ServerRuntime) {
        if let Some(listen) = self.harness_listener {
            let socket = self.socket_path.clone();
            runtime
                .spawn_background_task(async move {
                    if let Err(error) = listen(socket).await {
                        crate::logging::error(&format!("Harness listener failed: {error:#}"));
                    }
                })
                .await;
        }
    }
}
