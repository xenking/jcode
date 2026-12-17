use serde::{Deserialize, Serialize};

/// Public-key Harness API and daemon federation listener (requires the `iroh`
/// build feature).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct IrohConfig {
    pub enabled: bool,
    /// Reach peers only through the relay, never by direct IP paths. For
    /// networks that block direct UDP, and to test the relayed path.
    pub relay_only: bool,
}
