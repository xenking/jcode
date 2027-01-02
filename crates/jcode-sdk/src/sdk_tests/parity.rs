//! Parity between the Rust and TypeScript SDKs.
//!
//! Second-order dogfooding only works if the two SDKs stay the same shape. If
//! the Rust one drifts into "whatever external client happened to need", external client
//! stops telling us anything about the TypeScript one and we are back to
//! validating the TS SDK with examples written to make it look good.
//!
//! So the capability list below is the contract, and both SDKs are checked
//! against it: a method added to one and not the other fails here. Naming is
//! the only translation (`snake_case` in Rust, `camelCase` in TS); semantics
//! and arity are expected to match.
//!
//! What is deliberately *not* checked: error handling, streaming style, and
//! launch strategy. `Result` versus `throw`, channels versus `EventEmitter`,
//! and "attach to the user's jcode" versus "provision a private instance" are
//! places where forcing symmetry would produce an un-idiomatic SDK in one
//! language to flatter the other.

/// One capability, named in both SDKs' conventions.
struct Capability {
    /// Rust method on `JcodeClient`.
    rust: &'static str,
    /// TypeScript method on `JcodeClient`.
    ts: &'static str,
}

/// The shared surface. Adding a capability means adding it here first.
const CAPABILITIES: &[Capability] = &[
    cap("connect", "connect"),
    cap("launch", "launch"),
    cap("list_sessions", "listSessions"),
    cap("list_sessions_limited", "listSessionsLimited"),
    cap("list_sessions_with_options", "listSessions"),
    cap("archive_session", "archiveSession"),
    cap("restore_session", "restoreSession"),
    cap("set_retention_policy", "setRetentionPolicy"),
    cap("create_session", "createSession"),
    cap("create_session_with_options", "createSession"),
    cap("attach_session", "attachSession"),
    cap(
        "attach_session_with_pending_asks",
        "attachSessionWithPendingAsks",
    ),
    cap("fork_session", "forkSession"),
    cap("fork_side_question", "forkSideQuestion"),
    cap("list_side_questions", "listSideQuestions"),
    cap("get_side_question_history", "getSideQuestionHistory"),
    cap("promote_side_question", "promoteSideQuestion"),
    cap("transfer_session", "transferSession"),
    cap("detach_session", "detachSession"),
    cap("close_session", "closeSession"),
    cap("send_message", "sendMessage"),
    cap(
        "send_message_with_attachments",
        "sendMessageWithAttachments",
    ),
    cap("send_skill_message", "sendSkillMessage"),
    cap("send_message_with_reminder", "sendMessageWithReminder"),
    cap("send_system_reminder", "sendSystemReminder"),
    cap("cancel", "cancel"),
    cap("retry_egress", "retryEgress"),
    cap("force_stop_turn", "forceStopTurn"),
    cap("soft_interrupt", "softInterrupt"),
    cap("soft_interrupt_with_images", "softInterruptWithImages"),
    cap("queue_prompt", "queuePrompt"),
    cap("queue_prompt_with_reminder", "queuePromptWithReminder"),
    cap("queue_prompt_with_skill", "queuePromptWithSkill"),
    cap("queue_skill_invocation", "queueSkillInvocation"),
    cap("set_queued_prompt_mode", "setQueuedPromptMode"),
    cap("interrupt_queued_prompt", "interruptQueuedPrompt"),
    cap("interrupt_queued_prompts", "interruptQueuedPrompts"),
    cap("get_queued_prompts", "getQueuedPrompts"),
    cap("remove_queued_prompt", "removeQueuedPrompt"),
    cap("reorder_queued_prompts", "reorderQueuedPrompts"),
    cap("set_queued_prompt_editing", "setQueuedPromptEditing"),
    cap("edit_queued_prompt", "editQueuedPrompt"),
    cap("edit_queued_prompt_with_attachments", "editQueuedPrompt"),
    cap("get_history", "getHistory"),
    cap("get_history_page", "getHistoryPage"),
    cap("get_history_page_with_trace", "getHistoryPageWithTrace"),
    cap("get_clean_history_page", "getCleanHistoryPage"),
    cap(
        "get_history_page_compact_errors",
        "getHistoryPageCompactErrors",
    ),
    cap("get_history_image", "getHistoryImage"),
    cap("get_history_attachment", "getHistoryAttachment"),
    cap("get_prompt_previews", "getPromptPreviews"),
    cap("get_compacted_history", "getCompactedHistory"),
    cap("get_history_with_images", "getHistoryWithImages"),
    cap("peek_session", "peekSession"),
    cap("clear", "clear"),
    cap("rewind", "rewind"),
    cap("rewind_transcript", "rewindTranscript"),
    cap("rewind_undo", "rewindUndo"),
    cap("respond_to_ask", "respondToAsk"),
    cap(
        "respond_to_ask_with_attachments",
        "respondToAskWithAttachments",
    ),
    cap("respond_to_permission", "respondToPermission"),
    cap("list_models", "listModels"),
    cap("list_draft_models", "listDraftModels"),
    cap("list_draft_skills", "listDraftSkills"),
    cap("transcribe_audio", "transcribeAudio"),
    cap("transcribe_stream_start", "transcribeStreamStart"),
    cap("get_runtime_info", "getRuntimeInfo"),
    cap("runtime_command", "runtimeCommand"),
    cap("usage_stats", "usageStats"),
    cap("set_api_key", "setApiKey"),
    cap("clear_api_key", "clearApiKey"),
    cap("notify_auth_changed", "notifyAuthChanged"),
    cap("invalidate_usage", "invalidateUsage"),
    cap("session_git_head", "sessionGitHead"),
    cap("session_git", "sessionGit"),
    cap("replace_session_file", "replaceSessionFile"),
    cap("read_file", "readFile"),
    cap("resolve_file_references", "resolveFileReferences"),
    cap("open_file_reference", "openFileReference"),
    cap("find_files", "findFiles"),
    cap("list_project_directories", "listProjectDirectories"),
    cap("search_text", "searchText"),
    cap("search_sessions", "searchSessions"),
    cap("file_status", "fileStatus"),
    cap("todo_state", "todoState"),
    cap("ack_todo_follow_up", "ackTodoFollowUp"),
    cap("set_model", "setModel"),
    cap("cancel_pending_model", "cancelPendingModel"),
    cap("set_model_switch", "setModelSwitch"),
    cap("set_context_cap", "setContextCap"),
    cap("set_compaction_threshold", "setCompactionThreshold"),
    cap("answer_routing_gate", "answerRoutingGate"),
    cap("routing_intent", "routingIntent"),
    cap("route_pin", "routePin"),
    cap("routing_view", "routingView"),
    cap("set_routing_multiplier", "setRoutingMultiplier"),
    cap("configure_tools", "configureTools"),
    cap("list_tools", "listTools"),
    cap("project_mcp", "projectMcp"),
    cap("submit_tool_result", "submitToolResult"),
    cap("set_reasoning_effort", "setReasoningEffort"),
    cap("set_speed_mode", "setSpeedMode"),
    cap("compact", "compact"),
    cap("rename_session", "renameSession"),
    cap("set_session_env", "setSessionEnv"),
    cap("set_session_saved", "setSessionSaved"),
    cap("set_spawn_grant", "setSpawnGrant"),
    cap("applet_action", "appletAction"),
    cap(
        "applet_action_with_attachments",
        "appletActionWithAttachments",
    ),
    cap("close_applet", "closeApplet"),
    cap("cancel_soft_interrupts", "cancelSoftInterrupts"),
    cap("cancel_soft_interrupts_by_id", "cancelSoftInterruptsById"),
    cap("cancel_soft_interrupt", "cancelSoftInterrupt"),
    cap("soft_interrupt_with_id", "softInterruptWithId"),
    cap("background_tool", "backgroundTool"),
    cap("background_tool_result", "backgroundToolResult"),
    cap("ping", "ping"),
    cap("run", "run"),
    cap("run_structured", "runStructured"),
    cap("events", "events"),
    cap("global_events", "globalEvents"),
    cap("request", "request"),
    cap("notify", "notify"),
    cap("supports", "supports"),
];

const fn cap(rust: &'static str, ts: &'static str) -> Capability {
    Capability { rust, ts }
}

#[test]
fn history_row_ids_field_and_capability_are_on_both_sdks() {
    let message = crate::HistoryMessage {
        id: Some("session_1:message_1:0".into()),
        timestamp_ms: None,
        response_stats: None,
        author: None,
        role: "user".into(),
        content: "hello".into(),
        attachments: Vec::new(),
        tool: None,
        ask: None,
        memory: None,
    };
    assert_eq!(message.id.as_deref(), Some("session_1:message_1:0"));
    assert_eq!(crate::HISTORY_ROW_IDS_CAPABILITY, "history_row_ids");
    let Some(protocol) = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../sdk/typescript/src/protocol.ts")
        .to_str()
        .and_then(|path| std::fs::read_to_string(path).ok())
    else {
        return;
    };
    assert!(protocol.contains("id?: string;"));
    assert!(protocol.contains("HISTORY_ROW_IDS_CAPABILITY = \"history_row_ids\""));
}

/// Every shared capability exists in the Rust SDK.
#[test]
fn the_rust_sdk_implements_every_shared_capability() {
    let methods = rust_public_methods();
    let missing: Vec<&str> = CAPABILITIES
        .iter()
        .map(|c| c.rust)
        .filter(|name| !methods.iter().any(|method| method == name))
        .collect();
    assert!(
        missing.is_empty(),
        "the shared SDK surface names capabilities the Rust SDK does not have: \
         {missing:?}. Implement them in client.rs, or remove them from \
         CAPABILITIES if the capability is being dropped from both SDKs."
    );
}

/// Every shared capability exists in the TypeScript SDK.
#[test]
fn the_typescript_sdk_implements_every_shared_capability() {
    let Some(methods) = ts_public_methods() else {
        // Vendored builds without the sdk/ tree: nothing to compare against.
        return;
    };
    let missing: Vec<&str> = CAPABILITIES
        .iter()
        .map(|c| c.ts)
        .filter(|name| !methods.iter().any(|method| method == name))
        .collect();
    assert!(
        missing.is_empty(),
        "the shared SDK surface names capabilities the TypeScript SDK does not \
         have: {missing:?}. A capability that exists only in Rust means \
         external client is exercising a design the shipped SDK does not have, which \
         is the drift this test exists to prevent."
    );
}

/// Neither SDK has a public capability that is missing from the shared list.
///
/// The direction that actually rots: someone adds a method to the Rust SDK for
/// external client, never touches the TS SDK, and the lists silently diverge. Failing
/// here forces the decision to be made rather than deferred.
#[test]
fn neither_sdk_has_an_untriaged_public_capability() {
    let rust = rust_public_methods();
    let known: std::collections::BTreeSet<&str> = CAPABILITIES.iter().map(|c| c.rust).collect();
    let untriaged: Vec<&String> = rust
        .iter()
        .filter(|name| !known.contains(name.as_str()))
        .filter(|name| !RUST_ONLY.contains(&name.as_str()))
        .collect();
    assert!(
        untriaged.is_empty(),
        "these public JcodeClient methods are in the Rust SDK but not in the \
         shared capability list: {untriaged:?}. Add each to CAPABILITIES with \
         its TypeScript counterpart, or to RUST_ONLY with a comment saying why \
         it is Rust-specific."
    );

    let Some(ts) = ts_public_methods() else {
        return;
    };
    let known: std::collections::BTreeSet<&str> = CAPABILITIES.iter().map(|c| c.ts).collect();
    let untriaged: Vec<&String> = ts
        .iter()
        .filter(|name| !known.contains(name.as_str()))
        .filter(|name| !TS_ONLY.iter().any(|(allowed, _)| allowed == &name.as_str()))
        .collect();
    assert!(
        untriaged.is_empty(),
        "these public JcodeClient methods are in the TypeScript SDK but not in the \
         shared capability list: {untriaged:?}. Add each to CAPABILITIES and the \
         Rust SDK, or to TS_ONLY with a reason when it is genuinely language-specific."
    );

    if !TS_ONLY.is_empty() {
        eprintln!(
            "warning: SDK parity has {} explicitly triaged TypeScript-only methods: {}",
            TS_ONLY.len(),
            TS_ONLY
                .iter()
                .map(|(name, _)| *name)
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
}

/// Rust-specific members, with the reason each one is not mirrored.
const RUST_ONLY: &[&str] = &[
    // Rust's native process transport/launch strategy. TypeScript accepts a
    // caller-supplied transport; a built-in SSH launcher is not yet mirrored.
    "connect_ssh",
    // Embedded Rust bridge for one native daemon, not an API capability.
    "connect_to_daemon",
    // Rust-only shared OpenSSH ownership lease for independent reconnects.
    "shared_ssh_transport",
    // TypeScript can inspect the handshake capabilities directly.
    "openrig_self_host_id",
    // Native Unix credential checks on the actual session socket.
    "local_session_daemon",
    "connect_with",
    "is_closed",
    "disconnect_reason",
    "socket_path",
    // Rollout cancellation is driven by Rust clients (TUI, Desktop); the
    // TypeScript SDK has no rollout surface yet.
    "cancel_rollout",
    // Rust's native SSH launcher; same rationale as `connect_ssh`.
    "connect_native_ssh",
    // Rust owns the optional iroh transport; TypeScript accepts a caller-supplied transport.
    "connect_iroh",
    "connect_iroh_with_relays",
    "connect_paired_harness",
    "pair_harness",
];

/// Public TypeScript methods not yet represented by an equivalent Rust method.
///
/// This is intentionally noisy technical debt, not a second capability list.
/// New TS methods fail the parity test unless they are implemented in Rust or
/// added here with a reviewable reason. Removing entries is the parity roadmap.
const TS_ONLY: &[(&str, &str)] = &[("close", "Rust closes through Drop")];

/// Every SDK source file that may hold `impl JcodeClient` blocks.
///
/// The list stays explicit so the checked surface is reviewable, but a
/// size-budget split that moves methods into a new file must register it
/// here or those methods silently escape the parity check.
/// `every_impl_file_is_scanned` enforces that registration.
const RUST_SOURCE_FILES: &[&str] = &[
    "client.rs",
    "bounded_history.rs",
    "client/drafts.rs",
    "client/transcription.rs",
    "client/file_previews.rs",
    "client/reply_attachments.rs",
    "client/global_session_workers.rs",
    "client/queued_prompts.rs",
    "client/routing.rs",
    "client/run.rs",
    "client/session_policy.rs",
    "client/session_tools.rs",
    "client/side_questions.rs",
    "native_ssh.rs",
    "iroh.rs",
    "local_bridge.rs",
    "paired_harness.rs",
    "structured.rs",
];

fn rust_client_source() -> String {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    RUST_SOURCE_FILES
        .iter()
        .map(|file| {
            std::fs::read_to_string(root.join(file)).unwrap_or_else(|error| {
                panic!("the Rust SDK source {file} must be readable: {error}")
            })
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// No `impl JcodeClient` block lives in a file the parity check skips.
#[test]
fn every_impl_file_is_scanned() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut unregistered = Vec::new();
    let mut pending = vec![root.clone()];
    while let Some(dir) = pending.pop() {
        if dir.file_name().and_then(|name| name.to_str()) == Some("sdk_tests") {
            continue;
        }
        for entry in std::fs::read_dir(&dir).expect("the Rust SDK source must be readable") {
            let path = entry.expect("the Rust SDK source must be readable").path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            if path.extension().and_then(|extension| extension.to_str()) != Some("rs") {
                continue;
            }
            let source =
                std::fs::read_to_string(&path).expect("the Rust SDK source must be readable");
            if !source.contains("impl JcodeClient {") {
                continue;
            }
            let relative = path
                .strip_prefix(&root)
                .expect("the source path is under src")
                .to_string_lossy()
                .replace('\\', "/");
            if !RUST_SOURCE_FILES.contains(&relative.as_str()) {
                unregistered.push(relative);
            }
        }
    }
    assert!(
        unregistered.is_empty(),
        "these files hold impl JcodeClient blocks but are missing from \
         RUST_SOURCE_FILES, so their public methods escape the parity check: \
         {unregistered:?}"
    );
}

fn ts_client_source() -> Option<String> {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/typescript/src/client.ts");
    std::fs::read_to_string(path).ok()
}

/// Public method names in `impl JcodeClient`.
fn rust_public_methods() -> Vec<String> {
    let source = rust_client_source();
    let mut methods = std::collections::BTreeSet::new();
    let mut remaining = source.as_str();
    while let Some(start) = remaining.find("impl JcodeClient {") {
        let body = &remaining[start..];
        let end = body.find("\n}").unwrap_or(body.len());
        methods.extend(body[..end].lines().filter_map(|line| {
            let rest = line.trim().strip_prefix("pub fn ")?;
            Some(
                rest.chars()
                    .take_while(|ch| ch.is_alphanumeric() || *ch == '_')
                    .collect::<String>(),
            )
        }));
        remaining = &body[end.min(body.len())..];
    }
    methods.into_iter().collect()
}

/// Public method names in the TypeScript `JcodeClient` class.
///
/// Methods are two-space-indented in this file. Private helpers are explicitly
/// excluded and overloads are deduplicated. Keeping this small parser here makes
/// the guard run under ordinary `cargo test`, without requiring Node or a TS AST.
fn ts_public_methods() -> Option<Vec<String>> {
    let source = ts_client_source()?;
    let start = source.find("export class JcodeClient")?;
    let mut methods = std::collections::BTreeSet::new();
    for line in source[start..].lines() {
        let Some(mut declaration) = line.strip_prefix("  ") else {
            continue;
        };
        if declaration.starts_with(' ') || declaration.starts_with("private ") {
            continue;
        }
        declaration = declaration.strip_prefix("static ").unwrap_or(declaration);
        declaration = declaration.strip_prefix("async ").unwrap_or(declaration);
        let Some(open) = declaration.find('(') else {
            continue;
        };
        let name = declaration[..open].split('<').next().unwrap_or_default();
        if !name.is_empty()
            && name
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '$')
        {
            methods.insert(name.to_string());
        }
    }
    Some(methods.into_iter().collect())
}
