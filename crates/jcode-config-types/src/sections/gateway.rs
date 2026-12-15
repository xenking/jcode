use serde::{Deserialize, Serialize};

/// WebSocket gateway configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GatewayConfig {
    /// Enable the WebSocket gateway (default: false)
    pub enabled: bool,
    /// Enable paired Harness clients on a loopback-only gateway.
    pub harness_enabled: bool,
    /// Exact browser origin for Harness tickets. Disabled when unset.
    pub harness_browser_origin: Option<String>,
    /// Allow a shell as the daemon user from a paired, ticket-authenticated browser.
    pub harness_browser_terminal: bool,
    /// Concurrent paired Harness WebSockets (default: 128, clamped to
    /// 1..=256). A paired Desktop holds one per open remote session plus its
    /// Desktop state link and short listing requests, so a machine with 17
    /// open tabs already needs about 20. A client over the limit gets HTTP 503.
    pub max_harness_connections: usize,
    /// TCP port to listen on (default: 7643)
    pub port: u16,
    /// Bind address (default: 0.0.0.0)
    pub bind_addr: String,
}

/// Default for [`GatewayConfig::max_harness_connections`].
pub const DEFAULT_MAX_HARNESS_CONNECTIONS: usize = 128;

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            harness_enabled: false,
            harness_browser_origin: None,
            harness_browser_terminal: false,
            max_harness_connections: DEFAULT_MAX_HARNESS_CONNECTIONS,
            port: 7643,
            bind_addr: "0.0.0.0".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_harness_connection_limit_is_a_gateway_setting() {
        assert_eq!(
            GatewayConfig::default().max_harness_connections,
            DEFAULT_MAX_HARNESS_CONNECTIONS
        );
        let parsed: GatewayConfig = toml::from_str("max_harness_connections = 64").unwrap();
        assert_eq!(parsed.max_harness_connections, 64);
        assert!(!parsed.harness_browser_terminal);
        let enabled: GatewayConfig = toml::from_str("harness_browser_terminal = true").unwrap();
        assert!(enabled.harness_browser_terminal);
    }
}
