use super::{Server, ServerRuntime, socket};

impl Server {
    /// The runtime owns the gateway listener and client accept loop.
    pub(super) async fn spawn_gateway(&self, runtime: ServerRuntime) {
        let config = self
            .gateway_config_override
            .clone()
            .unwrap_or_else(|| crate::config::config().gateway.clone());

        if !config.enabled {
            return;
        }
        let explicit = self.gateway_config_override.is_some()
            || jcode_env::var_os("JCODE_GATEWAY_ENABLED").is_some();
        if !gateway_owner(explicit, socket::is_shared_socket(&self.socket_path)) {
            crate::logging::debug(
                "Gateway not started: only the shared-socket daemon binds the configured gateway",
            );
            return;
        }

        let (client_tx, client_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gateway::GatewayClient>();

        let listener_runtime = runtime.clone();
        let daemon_socket = self.socket_path.clone();
        let bridge = self.harness_bridge;
        let (gateway_bind_addr, gateway_port) = (config.bind_addr.clone(), config.port);
        let listener_spawned = runtime
            .spawn_background_task(async move {
                if let Err(e) =
                    crate::gateway::run_gateway(config, client_tx, daemon_socket, bridge).await
                {
                    crate::logging::error(&format!(
                        "Gateway failed to listen on {}:{}: {}",
                        gateway_bind_addr, gateway_port, e
                    ));
                }
            })
            .await;
        if listener_spawned && !listener_runtime.spawn_gateway_accept_loop(client_rx).await {
            crate::logging::debug("Gateway accept loop not started: the server is shutting down");
        }
    }
}

/// Only the daemon on the shared socket binds the `[gateway]` from config: every
/// secondary server (test, seat, private socket) reads the same config and would
/// fight the shared daemon for its port. An explicit override or
/// `JCODE_GATEWAY_ENABLED` opts a secondary server in.
pub(super) fn gateway_owner(explicit: bool, shared_socket: bool) -> bool {
    explicit || shared_socket
}
