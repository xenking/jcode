use super::{McpPolicyIndex, Registry, WeakHost};
use crate::mcp::{McpAttachment, McpManager, McpServerConfig, create_mcp_tools_from_cached};
use crate::protocol::{SessionMcpServer, SessionMcpTransport};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, RwLock as StdRwLock, Weak};
use tokio::sync::RwLock;

type Manager = RwLock<McpManager>;

#[derive(Clone, Default)]
pub(super) struct ManagerSlot(Arc<StdRwLock<Weak<Manager>>>);

impl ManagerSlot {
    pub(in crate::tool) fn set(&self, manager: &Arc<Manager>) {
        *self.0.write().unwrap_or_else(|error| error.into_inner()) = Arc::downgrade(manager);
    }

    pub(super) fn get(&self) -> Option<Arc<Manager>> {
        self.0
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .upgrade()
    }
}

pub(crate) struct SessionMcpLease {
    host: WeakHost,
    attachment: Arc<McpAttachment>,
}

impl SessionMcpLease {
    pub(crate) async fn close(self) {
        let names = self.attachment.shutdown().await;
        if let Some(host) = self.host.upgrade() {
            host.refresh_mcp_tools(Vec::new(), &names).await;
        }
    }
}

impl McpPolicyIndex {
    /// A server finished its first connection attempt, whatever the outcome.
    fn settle(&mut self, server: &str) {
        self.connecting.remove(server);
        self.settled.notify_waiters();
    }

    /// A connecting server that has registered no tools yet.
    fn has_cold_server(&self) -> bool {
        self.connecting
            .iter()
            .any(|server| !self.current.values().any(|(owner, _)| owner == server))
    }
}

/// Settles one connecting MCP server when it drops.
pub(super) struct SettledOnDrop {
    policy: Arc<StdRwLock<McpPolicyIndex>>,
    server: String,
}

impl Drop for SettledOnDrop {
    fn drop(&mut self) {
        self.policy
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .settle(&self.server);
    }
}

impl Registry {
    /// Servers still making their first connection, so a script that runs
    /// during startup can wait for tools it would otherwise not see.
    pub(crate) fn mark_mcp_connecting(&self, servers: impl IntoIterator<Item = String>) {
        self.mcp_policy
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .connecting
            .extend(servers);
    }

    #[cfg(test)]
    pub(crate) fn mark_mcp_settled(&self, server: &str) {
        self.mcp_policy
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .settle(server);
    }

    /// Leaves `connecting` on every path out of one connection's handling,
    /// including early `continue`s, when the returned guard drops.
    pub(super) fn settle_on_drop(&self, server: String) -> SettledOnDrop {
        SettledOnDrop {
            policy: Arc::clone(&self.mcp_policy),
            server,
        }
    }

    /// Wait up to `max` for servers that are still connecting and have no
    /// tools registered yet (a server that was never listed has nothing cached
    /// to advertise). Returns at once when there is nothing to wait for, so a
    /// warm session pays nothing.
    pub(crate) async fn wait_for_cold_mcp_servers(&self, max: std::time::Duration) {
        let deadline = tokio::time::Instant::now() + max;
        loop {
            let (notify, cold) = {
                let index = self.mcp_policy.read().unwrap_or_else(|e| e.into_inner());
                (Arc::clone(&index.settled), index.has_cold_server())
            };
            if !cold {
                return;
            }
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            // A server may have settled between the check and `enable`.
            let still_cold = self
                .mcp_policy
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .has_cold_server();
            if !still_cold || tokio::time::timeout_at(deadline, notified).await.is_err() {
                return;
            }
        }
    }

    pub(crate) async fn attach_session_mcp(
        &self,
        servers: Vec<SessionMcpServer>,
        cwd: &Path,
    ) -> Result<SessionMcpLease> {
        let manager = self
            .mcp_manager
            .get()
            .context("MCP registry is not initialized")?;
        let mut configs = HashMap::with_capacity(servers.len());
        {
            let manager = manager.read().await;
            let configured = manager.load_fresh_config();
            let connected = manager.connected_servers().await;
            for server in servers {
                let SessionMcpServer { name, transport } = server;
                anyhow::ensure!(!name.trim().is_empty(), "Session MCP server name is empty");
                anyhow::ensure!(
                    !configured.servers.contains_key(&name) && !connected.contains(&name),
                    "MCP server '{name}' is already registered in this session"
                );
                anyhow::ensure!(
                    configs.insert(name, server_config(transport)).is_none(),
                    "Duplicate session MCP server name"
                );
            }
        }
        let attachment = McpAttachment::connect(configs, cwd).await?;
        let lease = SessionMcpLease {
            host: self.downgrade(),
            attachment,
        };
        let manager_read = manager.read().await;
        manager_read.attach(&lease.attachment)?;
        let names = lease.attachment.server_names();
        let mut tools = Vec::new();
        for name in &names {
            if let Some(defs) = manager_read.server_tools(name).await {
                tools.extend(create_mcp_tools_from_cached(
                    name,
                    &defs,
                    Arc::clone(&manager),
                ));
            }
        }
        drop(manager_read);
        self.refresh_mcp_tools(tools, &names).await;
        Ok(lease)
    }
}

fn server_config(transport: SessionMcpTransport) -> McpServerConfig {
    use SessionMcpTransport::{Http, Sse, Stdio};
    let mut config = McpServerConfig {
        command: String::new(),
        args: Vec::new(),
        env: HashMap::new(),
        shared: false,
        transport: match &transport {
            Stdio { .. } => None,
            Http { .. } => Some("http".into()),
            Sse { .. } => Some("sse".into()),
        },
        url: None,
        headers: HashMap::new(),
        enabled: None,
        disabled: None,
        timeout_secs: None,
        approval: Default::default(),
        approve_free: Vec::new(),
    };
    match transport {
        Stdio { command, args, env } => {
            config.command = command;
            config.args = args;
            config.env = env.into_iter().map(|var| (var.name, var.value)).collect();
        }
        Http { url, headers } | Sse { url, headers } => {
            config.url = Some(url);
            config.headers = headers
                .into_iter()
                .map(|header| (header.name, header.value))
                .collect();
        }
    }
    config
}
