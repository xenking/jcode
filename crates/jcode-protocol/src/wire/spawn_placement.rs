use serde::{Deserialize, Serialize};

/// Placement for a remote spawn. `peer` is a 64-hex daemon ID or a link label.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnPlacement {
    pub peer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}
