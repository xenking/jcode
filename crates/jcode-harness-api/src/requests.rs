//! Client-to-server requests: the curated stable surface.

use serde::{Deserialize, Serialize};

pub mod rig_projection {
    //! Wire types for capability-gated Iroh owner-device projections.
    //!
    //! These extension frames are purposely not variants of the local `ApiRequest`.
    //! The Iroh gate owns their validation and authorization.

    use std::path::PathBuf;

    use serde::{Deserialize, Serialize};

    /// Request body for `install_rig_skill`, carried beside `v`, `id` and `req`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct InstallRigSkill {
        #[serde(default, skip_serializing_if = "Option::is_none", alias = "rig")]
        pub rig_id: Option<String>,
        #[serde(alias = "seat_id")]
        pub seat: String,
        #[serde(alias = "seat_generation")]
        pub generation: String,
        #[serde(alias = "target_cwd")]
        pub working_dir: PathBuf,
        pub skill: RigSkillBundle,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub operation_id: Option<String>,
    }

    /// One version-1 bundle. The schema version does not version the file contents.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct RigSkillBundle {
        pub name: String,
        pub version: u32,
        pub files: Vec<RigSkillFile>,
    }

    /// A single file relative to its projected skill directory.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct RigSkillFile {
        pub path: String,
        pub sha256: String,
        pub content_base64: String,
    }

    /// `merge_rig_agents` request frame, sent only after capability negotiation.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct MergeRigAgentsGuidance {
        pub v: u32,
        pub id: u64,
        pub req: String,
        #[serde(default, skip_serializing_if = "Option::is_none", alias = "rig")]
        pub rig_id: Option<String>,
        #[serde(alias = "seat_id")]
        pub seat: String,
        #[serde(alias = "seat_generation")]
        pub generation: String,
        #[serde(alias = "target_cwd")]
        pub working_dir: PathBuf,
        /// Required on the wire. Null means do not replace an existing managed block.
        #[serde(deserialize_with = "Deserialize::deserialize")]
        pub expected_sha256: Option<String>,
        pub content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub operation_id: Option<String>,
    }

    /// `prune_rig_skills` request frame, scoped to one grant and complete active set.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct PruneRigSkills {
        pub v: u32,
        pub id: u64,
        pub req: String,
        #[serde(alias = "rig")]
        pub rig_id: String,
        #[serde(alias = "seat")]
        pub seat_id: String,
        #[serde(alias = "generation")]
        pub seat_generation: String,
        #[serde(alias = "working_dir")]
        pub target_cwd: PathBuf,
        pub active_skill_names: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub operation_id: Option<String>,
    }

    /// Body of `rig_skills_pruned`, excluding the usual Harness envelope.
    #[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct PruneRigSkillsReceipt {
        pub removed: Vec<String>,
        pub skipped_modified: Vec<String>,
        pub unchanged: Vec<String>,
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;

        #[test]
        fn projection_ids_are_optional_on_all_three_requests() {
            fn round_trip<T: serde::de::DeserializeOwned + Serialize>(
                mut value: serde_json::Value,
            ) {
                for operation in [None, Some("attempt-1")] {
                    if let Some(id) = operation {
                        value["operation_id"] = json!(id);
                    }
                    let typed: T = serde_json::from_value(value.clone()).unwrap();
                    assert_eq!(serde_json::to_value(typed).unwrap(), value);
                }
            }
            round_trip::<InstallRigSkill>(json!({
                "rig_id": "r", "seat": "s", "generation": "g", "working_dir": "/work",
                "skill": {"name": "a", "version": 1, "files": []}
            }));
            round_trip::<MergeRigAgentsGuidance>(json!({
                "v": 1, "id": 1, "req": "merge_rig_agents", "rig_id": "r", "seat": "s",
                "generation": "g", "working_dir": "/work", "expected_sha256": null, "content": "a\n"
            }));
            round_trip::<PruneRigSkills>(json!({
                "v": 1, "id": 1, "req": "prune_rig_skills", "rig_id": "r", "seat_id": "s",
                "seat_generation": "g", "target_cwd": "/work", "active_skill_names": []
            }));
        }
    }
}

/// A session-local tool executed by the client, or an effective tool description.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionToolDefinition {
    pub name: String,
    pub description: String,
    /// JSON Schema for the input. Must be a JSON object.
    pub parameters: serde_json::Map<String, serde_json::Value>,
}

/// Replacement tool configuration for a live session, not a patch.
/// Reconfigure after daemon restart or loading a persisted session. Custom
/// tools execute on the configuring client's connection.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ToolConfiguration {
    /// Omitted/null inherits defaults. Empty disables all built-in/MCP tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled: Vec<String>,
    /// Additive custom tools, overriding a built-in/MCP tool with the same name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom: Vec<SessionToolDefinition>,
}

/// Delivery point for a prompt queued while a turn is running.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QueuedPromptMode {
    Steer,
    AfterYield,
    Queue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuedPromptRemovalOutcome {
    Removed,
    InFlight,
    AlreadyDelivered,
    NotFound,
}

/// Result of replacing a still-queued prompt's content in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuedPromptEditOutcome {
    Edited,
    InFlight,
    AlreadyDelivered,
    NotFound,
}

/// A daemon-owned queued user prompt, including its optional active skill.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(from = "QueuedPromptWire", into = "QueuedPromptWire")]
pub struct QueuedPrompt {
    pub client_id: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<jcode_session_types::Attachment>,
    pub mode: QueuedPromptMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_skill: Option<String>,
    /// True while a client holds this prompt open for editing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub editing: bool,
}

#[derive(Serialize, Deserialize)]
struct QueuedPromptWire {
    client_id: String,
    content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    images: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<jcode_session_types::Attachment>,
    mode: QueuedPromptMode,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    fifo_queue: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_skill: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    editing: bool,
}

impl From<QueuedPrompt> for QueuedPromptWire {
    fn from(prompt: QueuedPrompt) -> Self {
        let fifo_queue = prompt.mode == QueuedPromptMode::Queue;
        Self {
            client_id: prompt.client_id,
            content: prompt.content,
            images: prompt.images,
            attachments: prompt.attachments,
            mode: if fifo_queue {
                QueuedPromptMode::AfterYield
            } else {
                prompt.mode
            },
            fifo_queue,
            active_skill: prompt.active_skill,
            editing: prompt.editing,
        }
    }
}

impl From<QueuedPromptWire> for QueuedPrompt {
    fn from(prompt: QueuedPromptWire) -> Self {
        Self {
            client_id: prompt.client_id,
            content: prompt.content,
            images: prompt.images,
            attachments: prompt.attachments,
            mode: if prompt.fifo_queue {
                QueuedPromptMode::Queue
            } else {
                prompt.mode
            },
            active_skill: prompt.active_skill,
            editing: prompt.editing,
        }
    }
}

/// `hello_ok` advertises this only when the daemon can run a dictation backend
/// on uploaded audio. Check it before sending `TranscribeAudio`.
pub const TRANSCRIBE_CAPABILITY: &str = "transcribe_v1";

/// `hello_ok` advertises this when the bridge answers `ListDraftSkills`.
pub const DRAFT_SKILLS_CAPABILITY: &str = "draft_skills";

/// `hello_ok` advertises this when the daemon answers `CloseSession`.
pub const SESSION_CLOSE_CAPABILITY: &str = "session_close";

/// `hello_ok` advertises this when history rows carry stable [`crate::HistoryMessage::id`] values.
/// Contract: `<session_id>:<stored_message.id>:<stored_timestamp_ms|none>:<duplicate_ordinal>:<row_ordinal>` is unique within a reply and unchanged for a stored row across fetches, restart insertions and compaction; display-only rows with no canonical rendered origin carry none.
pub const HISTORY_ROW_IDS_CAPABILITY: &str = "history_row_ids";

/// Largest WAV the daemon accepts. Mirrors the voice crate's `MAX_AUDIO_BYTES`
/// (five minutes of 16 kHz mono PCM16 is 9.6 MB). The base64 frame is a third
/// larger, well inside the bridge's 64 MiB frame bound.
pub const MAX_TRANSCRIBE_WAV_BYTES: usize = 10 * 1024 * 1024;

/// Largest base64 `wav` string that can hold [`MAX_TRANSCRIBE_WAV_BYTES`].
pub const MAX_TRANSCRIBE_WAV_BASE64_BYTES: usize = MAX_TRANSCRIBE_WAV_BYTES.div_ceil(3) * 4;

/// Curated request surface. Internally-tagged on `"req"`.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "req", rename_all = "snake_case")]
pub enum ApiRequest {
    /// Discover routes for a new local conversation without creating it.
    ListDraftModels,
    /// List the skills a new conversation in `working_dir` would offer,
    /// without creating it. Replies with `DraftSkills`. Requires the
    /// `draft_skills` capability.
    ListDraftSkills {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_dir: Option<String>,
    },
    /// List immediate project directories on the runtime machine before a session exists.
    ListProjectDirectories {
        directory: String,
    },
    /// Version negotiation. Must be the first frame on a connection.
    Hello {
        min_version: u32,
        max_version: u32,
        /// Client name and version, e.g. "external-client/0.1.0".
        client: String,
        /// Opt in only when this client renders user_response tool calls.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_user_response: bool,
        /// Explicit applet renderer capability. Absent retains legacy behavior.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supports_applets: Option<bool>,
        /// Opt in only when this client can sandbox inline_html previews.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_inline_html: bool,
        /// Accept tool_output_delta prefixes before a final tool_done.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        supports_tool_output_delta: bool,
    },

    /// List sessions visible to this client.
    ListSessions {
        /// Include sessions the user archived through this API.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        include_archived: bool,
        /// Select at most this many persisted sessions, prioritizing bookmarks
        /// and then recency. Connected user sessions are included separately.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },

    /// Reversibly hide a session from the default list. Its transcript remains
    /// on disk and can be restored at any time.
    ArchiveSession {
        session_id: String,
    },

    /// Put an archived session back in the default list.
    RestoreSession {
        session_id: String,
    },

    /// Configure automatic archival of inactive sessions. `None` disables it.
    SetRetentionPolicy {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        archive_after_days: Option<u32>,
    },

    /// Create a new session (optionally in a working directory) and attach.
    CreateSession {
        /// Requires `agent_started_session_v1` and a fresh connection.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        agent_started: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_dir: Option<String>,
        /// Replace the complete assembled system prompt for this session.
        /// An empty string is an explicit empty override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system_prompt: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_allowlist: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        read_only: bool,
        /// Override the server's follow-up defaults for this new session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        followup_policy: Option<crate::SessionFollowupPolicy>,
    },

    /// Attach to an existing session and subscribe to its event stream.
    AttachSession {
        session_id: String,
    },

    /// Clone an attached session's transcript into a new, idle session.
    ForkSession {
        session_id: String,
    },

    /// Fork the attached session into a durable side topic.
    ForkSideQuestion {
        session_id: String,
    },

    /// Read the parent's direct side topics, newest creation first, without attaching.
    ListSideQuestions {
        parent_session_id: String,
    },

    /// Read only the child-authored conversation, without attaching.
    GetSideQuestionHistory {
        session_id: String,
    },

    /// Make an existing side topic visible in the normal session catalog.
    PromoteSideQuestion {
        session_id: String,
    },

    /// Create a fresh session containing a runtime-compacted handoff.
    /// The parent remains unchanged. Replies with `SessionForked`.
    TransferSession {
        session_id: String,
    },

    /// Detach from the currently attached session.
    DetachSession {
        session_id: String,
    },

    /// Close a session: stop its running turn, drop queued prompts, and release
    /// it from memory. Replies with `SessionClosed` after the turn has exited.
    CloseSession {
        session_id: String,
    },

    /// Send a user message to the attached session.
    SendMessage {
        session_id: String,
        content: String,
        /// Hidden recovery/context instruction, not a user transcript message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system_reminder: Option<String>,
        /// Images and videos as `(MIME type, standard base64)` pairs, without data URL prefixes.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<(String, String)>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<jcode_session_types::Attachment>,
        /// Persist the message as context without starting a model turn.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        no_reply: bool,
        /// Clear cache protection only as part of admitting this explicit user turn.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resume_cache_pause: bool,
    },

    /// Send a user message with a daemon-resolved skill, preserving TUI journal semantics.
    SendSkillMessage {
        session_id: String,
        content: String,
        active_skill: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system_reminder: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<(String, String)>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<jcode_session_types::Attachment>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        resume_cache_pause: bool,
    },

    /// Replace the attached session's tool configuration.
    ConfigureTools {
        session_id: String,
        tools: ToolConfiguration,
    },

    /// List the effective tools available to the attached session.
    ListTools {
        session_id: String,
    },

    /// Complete a client-executed custom tool call. Acknowledged with `Ok`.
    ToolResult {
        session_id: String,
        call_id: String,
        output: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },

    /// Cancel the in-flight generation.
    Cancel {
        session_id: String,
    },
    /// Ask an attached turn waiting on required egress to probe immediately.
    RetryEgress {
        session_id: String,
    },

    /// Abort a nonresponsive turn. Requires `force_stop_turn_v1`.
    ForceStopTurn {
        session_id: String,
    },

    /// Inject a message at the next safe point without cancelling.
    SoftInterrupt {
        session_id: String,
        content: String,
        /// Images and videos as `(MIME type, standard base64)` pairs, without data URL prefixes.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<(String, String)>,
        #[serde(default)]
        urgent: bool,
        /// Opaque caller id. Echoed in `soft_interrupt_injected` and accepted
        /// by `cancel_soft_interrupts { client_ids }`. Requires the
        /// `soft_interrupt_ids` capability; older bridges ignore it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
    },

    /// Queue a prompt using the daemon's persistent session queue.
    QueuePrompt {
        session_id: String,
        client_id: String,
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<(String, String)>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<jcode_session_types::Attachment>,
        mode: QueuedPromptMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        author: Option<jcode_session_types::MessageAuthor>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system_reminder: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active_skill: Option<String>,
        /// Run this skill for this turn. Content starts with `/skill:<name>`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_skill: Option<String>,
    },
    SetQueuedPromptMode {
        session_id: String,
        client_id: String,
        mode: QueuedPromptMode,
    },
    InterruptQueuedPrompt {
        session_id: String,
        client_id: String,
    },
    /// Requires queued_prompt_batch_interrupt_v1.
    InterruptQueuedPrompts {
        session_id: String,
        ids: Vec<String>,
    },
    CancelRollout {
        session_id: String,
        rollout_id: String,
    },
    GetQueuedPrompts {
        session_id: String,
    },
    RemoveQueuedPrompt {
        session_id: String,
        client_id: String,
        prompt_id: String,
    },
    ReorderQueuedPrompts {
        session_id: String,
        client_id: String,
        order: Vec<String>,
    },
    /// Requires queued_prompt_editing. Hold a queued prompt open for editing so
    /// the daemon cannot deliver it until it is saved, cancelled, or the
    /// holding connection drops.
    SetQueuedPromptEditing {
        session_id: String,
        client_id: String,
        prompt_id: String,
        editing: bool,
    },
    /// Requires queued_prompt_editing. Replace a still-queued prompt in place,
    /// preserving its queue position, mode, and active skill.
    EditQueuedPrompt {
        session_id: String,
        client_id: String,
        prompt_id: String,
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<(String, String)>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<jcode_session_types::Attachment>,
    },

    /// Fetch conversation history.
    GetHistory {
        session_id: String,
    },

    GetHistoryPage {
        session_id: String,
        before: Option<String>,
        limit: usize,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        compact_error_runs: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        clean_chat: bool,
    },

    /// Text-only owner prompt previews by session-wide ordinal.
    GetPromptPreviews {
        session_id: String,
        from: usize,
        limit: usize,
    },

    GetHistoryImageChunk {
        session_id: String,
        key: String,
        offset: usize,
    },

    ListSessionImages {
        session_id: String,
    },
    GetSessionImage {
        session_id: String,
        image_id: String,
        offset: usize,
    },

    /// Inspect context without attaching. No session ID means a new draft.
    SessionContextBreakdown {
        session_id: Option<String>,
        /// Draft model spec. Existing sessions always use their own route.
        model: Option<String>,
        /// Draft working directory. Ignored for existing sessions.
        cwd: Option<String>,
        /// Return only the meter, omitting categories and the residual.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        summary_only: bool,
        /// Report snapcompact separately instead of counting it in Conversation.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        include_snapcompact: bool,
    },

    /// Preview or confirm local elision of old tool outputs in one open session.
    SessionShakeTools {
        session_id: String,
        action: crate::ShakeToolsAction,
    },

    /// Expand the archived portion of an attached session's transcript.
    GetCompactedHistory {
        session_id: String,
        visible_messages: usize,
    },

    /// Fetch the tail of *any* session's conversation, attached or not.
    ///
    /// `GetHistory` can only answer for the session this connection is
    /// attached to, because it is routed through the daemon's attachment.
    /// A client showing several sessions at once (a switcher, an overview, a
    /// dashboard) needs a glance at the others without attaching to each in
    /// turn, which would disturb the very sessions it is trying to preview.
    /// Served from the stored record and capped to the last `limit` messages.
    PeekSession {
        session_id: String,
        /// Messages to return from the end. Defaults to a small tail.
        #[serde(default)]
        limit: Option<u32>,
    },

    /// Clear conversation history.
    Clear {
        session_id: String,
    },

    /// Rewind history to the given 1-based message index.
    Rewind {
        session_id: String,
        message_index: usize,
    },

    /// Rewind through a rendered transcript row. Reject a missing or ambiguous target.
    RewindTranscript {
        session_id: String,
        target: crate::RewindAnchor,
    },

    /// Reply to an `AskRequest` event.
    AskResponse {
        session_id: String,
        request_id: String,
        response: crate::AskResponse,
    },
    /// One submission. Requires `reply_attachments_v1` on both the bridge and daemon.
    ReplyWithAttachments {
        session_id: String,
        reply: Box<crate::AttachedReply>,
        attachments: Vec<crate::ReplyAttachment>,
    },

    /// Put an ask in front of a person in the attached session on this
    /// client's behalf, with no model turn and no message in the user's name.
    /// Same questions, fields and native body as the agent's `ask` tool; every
    /// attached client shows the card and answers sync. Replies with
    /// `ClientAskState`. Its end arrives as `ClientAskResolved`. Opening a key
    /// that is still open returns that ask unchanged. Requires `client_asks`.
    OpenClientAsk {
        session_id: String,
        opened_by: crate::AskOpener,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        questions: Vec<crate::AskQuestion>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<crate::AskBody>,
    },

    /// Replace the questions or body of a client-opened ask. Replies with
    /// `ClientAskState` carrying the new revision.
    UpdateClientAsk {
        session_id: String,
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        questions: Option<Vec<crate::AskQuestion>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<crate::AskBody>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        clear_body: bool,
    },

    /// Take back a client-opened ask; `reason` replaces its card.
    WithdrawClientAsk {
        session_id: String,
        request_id: String,
        reason: String,
    },

    /// The session's client-opened asks: still open, and the answered ones
    /// its transcript records. Replies with `ClientAsks`.
    ListClientAsks {
        session_id: String,
    },

    /// Reply to a `PermissionRequest` event.
    PermissionResponse {
        session_id: String,
        request_id: String,
        decision: PermissionDecision,
    },

    /// List the models this session can switch to.
    ///
    /// A client that cannot enumerate models cannot offer a model picker, so
    /// it is stuck on whatever the daemon defaulted to. Served from the
    /// catalog the daemon already reports on attach.
    ListModels {
        session_id: String,
    },

    /// Provider routes and active runtime identity for the attached session.
    GetRuntimeInfo {
        session_id: String,
    },

    /// Execute a runtime-backed command without a model turn. Requires
    /// `runtime_commands`. Invalid or unavailable actions return an error.
    RuntimeCommand {
        session_id: String,
        command: crate::RuntimeCommand,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
    },

    /// Persist an API-key credential in jcode's owner-only provider store and
    /// notify the daemon to reload it. OAuth tokens are intentionally excluded.
    SetApiKey {
        provider: String,
        api_key: String,
    },

    /// Remove a previously persisted API-key credential.
    ClearApiKey {
        provider: String,
    },

    /// Reload provider credentials already saved outside the harness (e.g. OAuth).
    /// No tokens or callback input travel in this request.
    NotifyAuthChanged {
        provider: String,
    },

    /// Drop the daemon's cached quota and quota cooldown for one subscription
    /// login after the client redeemed a banked usage reset out of band.
    /// `provider` is `claude` or `openai`. `account_label: None` is the default
    /// login. This never redeems a reset and carries no credentials.
    InvalidateUsage {
        provider: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_label: Option<String>,
    },

    /// Requires session_git_head_v1 and a matching confirmed attachment.
    SessionGitHead {
        session_id: String,
    },

    /// Requires session_git_view_v1 and an additional session_git_index_v1 grant for writes.
    SessionGit {
        session_id: String,
        action: crate::SessionGitAction,
    },

    /// Requires session_file_replace_v1. Omit content to validate without saving.
    /// expected_sha256 is the lower-case SHA-256 of the entire previous file.
    ReplaceSessionFile {
        session_id: String,
        path: String,
        expected_sha256: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
    },

    /// Read one UTF-8 file under the session working directory.
    ReadFile {
        session_id: String,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u64>,
    },

    /// Resolve file mentions on the attached session's host before making links.
    ResolveFileReferences {
        session_id: String,
        references: Vec<String>,
    },

    /// Read a previously resolved reference, rechecking existence and access.
    OpenFileReference {
        session_id: String,
        path: String,
    },

    /// List immediate entries of a directory under the session root.
    ListDirectory {
        session_id: String,
        path: String,
    },

    /// Find files by case-insensitive path substring under the session root.
    FindFiles {
        session_id: String,
        query: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },

    /// Search UTF-8 files for a literal text string.
    SearchText {
        session_id: String,
        query: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },

    /// Read safe filesystem metadata for a path under the session root.
    FileStatus {
        session_id: String,
        path: String,
    },

    /// Read the session's todo state (todos, plan, goals, deferred gate
    /// observations, long-session review clock) for client-side auto-poke and
    /// quality gates. Replies with `TodoState`. Requires `todo_state`.
    GetTodoState {
        session_id: String,
    },

    /// Apply the persistent effects of a follow-up decision made with
    /// `jcode_todo_policy::FollowUpPolicy` (consume the gate observation log,
    /// mark the long-session review delivered). Replies with `Ok`.
    AckTodoFollowUp {
        session_id: String,
        effects: jcode_todo_policy::TodoEffects,
    },

    /// Switch the session to a different model.
    ///
    /// `model` is an id from `ListModels`, e.g. `claude-opus-5`. A route
    /// suffix like `claude-opus-4-6[1m]` selects a specific context variant.
    SetModel {
        session_id: String,
        model: String,
    },

    /// Withdraw a model switch that `SetModel` queued behind a running turn.
    /// Replies with `Ok`, and `ModelSwitch { state: cancelled }` follows. With
    /// nothing queued the event carries no model.
    CancelPendingModel {
        session_id: String,
    },

    /// Answer a `RoutingGate` event. Replies with `Ok`, or an error when the
    /// gate is no longer waiting.
    RoutingGateAnswer {
        session_id: String,
        gate_id: String,
        choice: crate::RoutingGateChoice,
    },

    /// Set or read a routing intent for the session: pin, switch, hold, ack,
    /// paid, unstick or status. Replies with `RoutingStatus`.
    RoutingIntent {
        session_id: String,
        action: crate::RoutingIntentAction,
    },

    /// Read the routing configuration with live usage, for a settings page.
    /// Needs no attached session. Replies with `RoutingView`.
    GetRoutingView,
    /// Set or clear one account's capacity multiplier override. `multiplier:
    /// None` returns the account to its plan's multiplier. Needs no attached
    /// session. Replies with `RoutingView` carrying the updated view.
    SetRoutingMultiplier {
        account: String,
        #[serde(default)]
        multiplier: Option<f64>,
    },
    /// Read the runtime host's credential-free OAuth account usage snapshot.
    GetAccountUsage,

    /// Query the daemon's durable provider request statistics without attaching a session.
    GetUsageStats {
        query: crate::UsageStatsQuery,
    },

    /// Read one Desktop state space. Needs a dedicated connection with no
    /// attached session and the `desktop_state_v1` capability. Replies with
    /// `DesktopState`.
    DesktopStateGet {
        space: String,
    },

    /// Like `DesktopStateGet`, and push `DesktopStateChanged` for the space
    /// whenever another connection changes it.
    DesktopStateSubscribe {
        space: String,
    },

    /// Apply `changes` on top of `expected_rev`. A key another writer changed
    /// after `expected_rev` conflicts; other keys apply. Replies with
    /// `DesktopStateApplied`, `DesktopStateConflict` or `DesktopStateRejected`.
    DesktopStatePut {
        space: String,
        /// Writer label, shown to other subscribers on pushes.
        device: String,
        expected_rev: u64,
        changes: Vec<crate::DesktopStateChange>,
    },

    /// Transcribe one recording with the daemon's configured dictation backend.
    /// Needs no attached session and the `transcribe_v1` capability. `wav` is a
    /// base64 (standard alphabet, padded) mono PCM16 WAV of at most five minutes
    /// and 10 MiB decoded; the streaming providers need 16 kHz. `language` is a
    /// lowercase ISO 639-1 hint some backends use. Replies with
    /// `AudioTranscript`, or an `Error` with a `transcription_*` / `audio_*` code.
    /// Only one transcription runs per connection at a time.
    TranscribeAudio {
        wav: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
    },
    TranscribeStream(crate::TranscribeStream),

    /// Override the session context budget. Null or zero restores the default.
    SetContextCap {
        session_id: String,
        max_context_tokens: Option<usize>,
    },

    /// Override the session reactive compaction threshold, in tokens. Null or
    /// zero restores the configured threshold.
    SetCompactionThreshold {
        session_id: String,
        threshold_tokens: Option<usize>,
    },

    /// Set how much the model deliberates before answering.
    ///
    /// The cost/quality dial: `minimal`, `low`, `medium`, `high`, `xhigh`, or
    /// `max`, depending on what the provider supports. Providers that do not
    /// support it answer with an error rather than silently ignoring it.
    SetReasoningEffort {
        session_id: String,
        effort: String,
    },

    /// Select the session's execution speed without changing reasoning effort.
    SetSpeedMode {
        speed_mode: crate::SpeedMode,
    },

    /// Summarize the transcript so far, freeing context.
    ///
    /// Without this a long-lived client eventually hits the context limit and
    /// has no recourse but to clear the conversation and lose everything.
    Compact {
        session_id: String,
    },

    /// Set a session's title, or clear it to restore the generated one.
    RenameSession {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },

    /// Edit the attached session's own grant or that of one of its live descendants.
    SetSpawnGrant {
        session_id: String,
        target_session_id: String,
        grant: jcode_session_types::SpawnGrantEdit,
    },

    /// Replace the session's process-local environment overlay. Empty clears it.
    SetSessionEnv {
        session_id: String,
        env: std::collections::HashMap<String, String>,
    },

    /// Name the attached session as a swarm member (one token of letters,
    /// digits, `@._-`, at most 64 characters, unique among live sessions).
    /// DMs it sends are signed with this name, and other sessions can address
    /// it by name. Persisted with the session. Requires `agent_messages_v1`.
    SetAgentName {
        session_id: String,
        name: String,
    },

    /// Send a swarm DM from the attached session to `to_session` (a session id
    /// or a unique live name), exactly as the session's own swarm tool would.
    /// The recipient sees `agent_message`, not a user prompt, and is woken.
    /// Answered by `agent_message_sent`. Requires `agent_messages_v1`.
    SendAgentMessage {
        session_id: String,
        to_session: String,
        message: String,
        /// Resolve the swarm from the exact recipient ID, as an explicitly cross-swarm DM.
        /// Requires `agent_messages_recipient_swarm_v1`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        recipient_swarm: bool,
        /// One-line summary shown instead of a long body.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tldr: Option<String>,
    },

    /// Bookmark (`saved: true`) or unbookmark a session. A non-empty `label`
    /// also becomes the session's title, announced with `SessionRenamed`.
    SetSessionSaved {
        session_id: String,
        saved: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },

    /// The user pressed something in an agent applet instance. The server
    /// stores `state` into the instance, then delivers the action to the agent.
    AppletAction {
        session_id: String,
        instance: String,
        action: jcode_applet_types::Action,
        #[serde(default)]
        state: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_key: Option<String>,
    },

    /// The user closed an agent applet instance. The agent is not woken.
    CloseApplet {
        session_id: String,
        instance: String,
    },

    /// Restore the history that the last `Rewind` removed.
    ///
    /// `Rewind` is destructive, so without an undo a client cannot offer it
    /// safely: a mis-click costs the user their conversation.
    RewindUndo {
        session_id: String,
    },

    /// Drop soft interrupts that have been queued but not yet delivered.
    ///
    /// The counterpart to `SoftInterrupt`: a client that lets a user queue a
    /// follow-up must also let them take it back before it lands.
    ///
    /// Without `client_ids`, clears the whole queue and replies `Ok`. With
    /// `client_ids`, removes only those and replies `SoftInterruptsCancelled`,
    /// decided atomically against injection.
    CancelSoftInterrupts {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_ids: Option<Vec<String>>,
    },

    /// Move the currently running tool call to the background so the turn can
    /// continue without waiting for it. The TUI's Alt+B. Replies
    /// `BackgroundToolResult` when the bridge advertises
    /// `background_tool_result`, otherwise `Ok` whether or not a tool ran.
    BackgroundTool {
        session_id: String,
    },

    /// Subscribe on this connection and return the current session snapshot.
    /// A second call changes the one task whose bounded output tail is included.
    WatchBackgroundTasks {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
    },

    /// Cancel an owned task if its snapshot indicates that cancellation is available.
    CancelBackgroundTask {
        session_id: String,
        task_id: String,
    },

    /// Search every stored session's transcript and titles.
    ///
    /// Answers from the daemon's own full-text index, so a client can offer
    /// global recall without re-reading gigabytes of session files. Carries no
    /// `session_id`: the search is cross-session by definition and must work
    /// before the client attaches to anything. Replies `SessionSearch`.
    SearchSessions {
        query: String,
        /// Cap for each section (titles, messages).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },

    /// Liveness check.
    Ping,

    /// Forward-compatibility catch-all. Servers reply with an error frame.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    Allow,
    AllowAlways,
    Deny,
}

impl std::fmt::Debug for ApiRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Self::ReplyWithAttachments { attachments, .. } = self {
            return f
                .debug_struct("ReplyWithAttachments")
                .field("count", &attachments.len())
                .finish();
        }
        if let Self::SessionGit { action, .. } = self {
            return f.debug_tuple("SessionGit").field(action).finish();
        }
        if let Self::ReplaceSessionFile { content, .. } = self {
            return f
                .debug_struct("ReplaceSessionFile")
                .field("bytes", &content.as_ref().map(String::len))
                .finish_non_exhaustive();
        }
        if let Self::DesktopStatePut {
            space,
            device,
            expected_rev,
            changes,
        } = self
        {
            return f
                .debug_struct("DesktopStatePut")
                .field("space", space)
                .field("device", device)
                .field("expected_rev", expected_rev)
                .field(
                    "keys",
                    &changes.iter().map(|change| &change.key).collect::<Vec<_>>(),
                )
                .finish();
        }
        if let Self::TranscribeStream(stream) = self {
            return stream.fmt(f);
        }
        if let Self::TranscribeAudio { wav, language } = self {
            return f
                .debug_struct("TranscribeAudio")
                .field("wav_base64_bytes", &wav.len())
                .field("language", language)
                .finish();
        }
        if let Self::SetSessionEnv { session_id, .. } = self {
            return f
                .debug_struct("SetSessionEnv")
                .field("session_id", session_id)
                .field("env", &"[REDACTED]")
                .finish();
        }
        match serde_json::to_value(self) {
            Ok(value) => std::fmt::Debug::fmt(&value, f),
            Err(_) => f.write_str("ApiRequest([unavailable])"),
        }
    }
}

#[cfg(test)]
mod session_env_tests {
    use super::*;

    #[test]
    fn session_environment_roundtrips_without_debug_secrets() {
        let request = ApiRequest::SetSessionEnv {
            session_id: "session-1".into(),
            env: [("TOKEN".into(), "private-secret".into())].into(),
        };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["req"], "set_session_env");
        assert_eq!(serde_json::from_value::<ApiRequest>(json).unwrap(), request);
        assert!(!format!("{request:?}").contains("private-secret"));
        assert!(!format!("{request:?}").contains("TOKEN"));
    }
}
