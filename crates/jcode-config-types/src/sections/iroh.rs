use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};

/// Public-key Harness API and daemon federation listener (requires the `iroh`
/// build feature).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IrohConfig {
    pub enabled: bool,
    /// Reach peers only through the relay, never by direct IP paths. For
    /// networks that block direct UDP, and to test the relayed path.
    pub relay_only: bool,
    /// Aggregate sender limit for federated blobs on relay paths, in KiB/s.
    pub relay_blob_kib_per_sec: NonZeroU32,
}

impl Default for IrohConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            relay_only: false,
            relay_blob_kib_per_sec: NonZeroU32::new(64).expect("nonzero relay rate"),
        }
    }
}
