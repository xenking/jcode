use serde::{Deserialize, Serialize};

/// Public-key Harness API listener (requires the `iroh` build feature).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct IrohConfig {
    pub enabled: bool,
}
