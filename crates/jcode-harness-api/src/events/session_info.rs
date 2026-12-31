use serde::{Deserialize, Serialize};

/// Cumulative changed lines, not the net diff. A replacement adds and removes
/// a line. Covers built-in write/edit/multiedit/patch/apply_patch only, not shell,
/// MCP or external changes. Repeated edits count again. Forks do not inherit
/// exact counters. Legacy transcript estimates may be incomplete or truncated.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionEditStats {
    pub added: u64,
    pub removed: u64,
    #[serde(default)]
    pub approximate: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionInfo {
    /// A non-headless user client is connected in the source daemon right now.
    /// Independent of lifecycle `status`, processing, and this API connection.
    /// False when unavailable from an older daemon.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub user_connected: bool,
    /// Cumulative built-in file-tool changes. Absent when unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_stats: Option<SessionEditStats>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<crate::SessionCatalogContext>,
    pub session_id: String,
    /// Swarm owner this agent reports to, not the transcript's fork parent.
    /// Absent for ordinary sessions and user-created forks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    /// Stable task/role label assigned when spawning or assigning a swarm agent.
    /// Separate from `title`, which remains the user's canonical display title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_label: Option<String>,
    /// Persisted effective authority when the session was spawned as a worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_grant: Option<jcode_session_types::SpawnGrant>,
    /// Last persisted swarm lifecycle status (for example `running`, `ready`,
    /// `completed`, or `failed`). Independent of this connection's `status`.
    /// Clients should tolerate new status strings and missing snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swarm_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    /// The effective persisted display title. A custom rename takes precedence
    /// over the generated or imported title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub status: String,
    /// Size of the session's stored record, in bytes.
    ///
    /// A cheap, monotonic proxy for "how much conversation is in here": a
    /// client can size or sort by it without fetching every transcript, which
    /// is the difference between an instant overview and one that stalls on a
    /// dozen history requests. Approximate by design; `None` when the server
    /// could not determine it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_bytes: Option<u64>,
    /// Whether the user pinned/saved this session. The default session-picker
    /// order puts saved sessions first.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub saved: bool,
    /// Optional label given with `/save <label>`. Pickers display and search it
    /// alongside the title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_label: Option<String>,
    /// Persisted transcript update time, used for newest-first ordering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<i64>,
    /// Most recent active-process timestamp when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_active_at_ms: Option<i64>,
    /// Archived sessions are hidden from the default list but never deleted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at_ms: Option<u64>,
}

impl SessionInfo {
    pub fn is_agent_started(&self) -> bool {
        // Older daemons still distinguish swarm ownership from a fork parent.
        self.context
            .as_ref()
            .and_then(|context| context.activity)
            .map_or_else(
                || self.parent_session_id.is_some(),
                |activity| activity.origin == crate::SessionOrigin::Agent,
            )
    }

    pub fn last_agent_activity_at_ms(&self) -> Option<i64> {
        self.context.as_ref()?.activity?.last_agent_activity_at_ms
    }

    pub fn last_message_at_ms(&self) -> Option<i64> {
        self.context
            .as_ref()?
            .activity?
            .last_message_at_ms
            .flatten()
    }

    /// True when the source explicitly supplied message activity, even if it found none.
    pub fn has_message_activity(&self) -> bool {
        self.context
            .as_ref()
            .and_then(|context| context.activity)
            .is_some_and(|activity| activity.last_message_at_ms.is_some())
    }
}
