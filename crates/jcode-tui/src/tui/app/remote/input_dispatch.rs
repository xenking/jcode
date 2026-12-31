use super::super::{PendingRemoteMessage, PendingSplitPrompt};
use super::*;
#[cfg(test)]
use crate::tui::app as app_mod;
use crate::tui::backend::{MessageContext, MessageOrigin};

#[expect(
    clippy::too_many_arguments,
    reason = "remote send needs explicit message payload, reminders, retry metadata, and image attachments"
)]
pub(in crate::tui::app) async fn begin_remote_send(
    app: &mut App,
    remote: &mut RemoteConnection,
    content: String,
    images: Vec<(String, String)>,
    is_system: bool,
    system_reminder: Option<String>,
    auto_retry: bool,
    retry_attempts: u8,
) -> Result<u64> {
    begin_remote_send_with_attachments(
        app,
        remote,
        content.clone(),
        images,
        Vec::new(),
        content,
        is_system,
        system_reminder,
        auto_retry,
        retry_attempts,
        MessageOrigin::Runtime,
        None,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "Carry voice origin through remote retries"
)]
pub(in crate::tui::app) async fn begin_remote_send_with_origin(
    app: &mut App,
    remote: &mut RemoteConnection,
    content: String,
    images: Vec<(String, String)>,
    is_system: bool,
    system_reminder: Option<String>,
    auto_retry: bool,
    retry_attempts: u8,
    jarvis_voice: bool,
    reconcile_turn: Option<String>,
) -> Result<u64> {
    begin_remote_send_with_attachments(
        app,
        remote,
        content.clone(),
        images,
        Vec::new(),
        content,
        is_system,
        system_reminder,
        auto_retry,
        retry_attempts,
        if jarvis_voice {
            MessageOrigin::JarvisVoice
        } else {
            MessageOrigin::Runtime
        },
        reconcile_turn,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "Carry wire and retry payloads independently"
)]
async fn begin_remote_send_with_attachments(
    app: &mut App,
    remote: &mut RemoteConnection,
    content: String,
    images: Vec<(String, String)>,
    attachments: Vec<jcode_session_types::Attachment>,
    retry_content: String,
    is_system: bool,
    system_reminder: Option<String>,
    auto_retry: bool,
    retry_attempts: u8,
    origin: MessageOrigin,
    reconcile_turn: Option<String>,
) -> Result<u64> {
    if let Err(error) = app.prepare_local_tools(remote).await {
        crate::logging::info(&format!(
            "RECOVERY_SEND_FAILED session_id={:?} previous_request_id={:?} request_id=unassigned phase=prepare content_bytes={} images={} retry_attempts={}",
            app.remote_session_id,
            app.current_message_id,
            content.len(),
            images.len(),
            retry_attempts
        ));
        return Err(error);
    }
    // Reload delivery is idempotent on the server: an exact repeat of its
    // hidden reminder is acknowledged with Done without running the agent.
    // Delivery does not imply successful execution, though. A provider failure
    // (including a fallback route switch) must resume that accepted turn rather
    // than replay the original delivery token. Keep the instructions, but mark
    // this as an execution retry. Do this at the shared send boundary so both
    // fallback resends and same-route retries behave identically.
    const EXECUTION_RETRY_PREFIX: &str = "<system-reminder>Retry the interrupted execution of the previous turn. Continue from the current conversation and completed tool results without repeating completed work.</system-reminder>\n\n";
    let recovery = app.cloud_recovery_reminder();
    let system_reminder = match (system_reminder, recovery.as_ref()) {
        (Some(reminder), Some(recovery)) => Some(format!("{reminder}\n\n{recovery}")),
        (None, Some(recovery)) => Some(recovery.clone()),
        (reminder, None) => reminder,
    };
    // Classify the final wire reminder, including cloud recovery context. A
    // cloud-only continuation otherwise bypasses the execution-retry marker.
    let system_reminder = system_reminder.map(|reminder| {
        if retry_attempts > 0
            && is_system
            && content.trim().is_empty()
            && images.is_empty()
            && !reminder.starts_with(EXECUTION_RETRY_PREFIX)
        {
            format!("{EXECUTION_RETRY_PREFIX}{reminder}")
        } else {
            reminder
        }
    });
    let msg_id = remote
        .send_message_with_attachments(
            content.clone(),
            images.clone(),
            attachments,
            MessageContext {
                system_reminder: system_reminder.clone(),
                active_skill: app.active_skill.clone(),
                origin,
                reconcile_turn,
            },
        )
        .await;
    let msg_id = match msg_id {
        Ok(id) => id,
        Err(error) => {
            // Errors can contain wire data, so keep diagnostics metadata-only.
            crate::logging::info(&format!(
                "RECOVERY_SEND_FAILED session_id={:?} request_id=unassigned previous_request_id={:?} phase=write content_bytes={} images={} retry_attempts={}",
                app.remote_session_id,
                app.current_message_id,
                content.len(),
                images.len(),
                retry_attempts
            ));
            return Err(error);
        }
    };
    crate::logging::info(&format!(
        "RECOVERY_SEND_SUBMITTED session_id={:?} request_id={} content_bytes={} images={} retry_attempts={} is_system={}",
        app.remote_session_id,
        msg_id,
        content.len(),
        images.len(),
        retry_attempts,
        is_system
    ));
    if !is_system {
        app.publish_user_image_previews(&images);
    }
    if recovery.is_some() {
        app.cloud_recovery.clear_after_delivery();
    }
    app.current_message_id = Some(msg_id);
    app.expire_local_resume_offer();
    app.deferred_stream_done_id = None;
    app.is_processing = true;
    app.reset_processing_interrupts();
    app.status = ProcessingStatus::Sending;
    app.status_detail = None;
    app.processing_started = Some(Instant::now());
    if !is_system {
        app.start_visible_turn();
    } else if !content.is_empty() {
        app.visible_turn_started.get_or_insert_with(Instant::now);
    }
    app.last_stream_activity = Some(Instant::now());
    app.remote_resume_activity = None;
    app.reset_stream_metrics();
    // A rejection can precede the first serving event. Preserve a control
    // selection for failover, never the last response's observed identity.
    app.hosted_failover_source =
        if app.is_serverless_session() && !app.remote_serverless_account_confirmed {
            app.serving_account()
        } else {
            None
        };
    // New turn -> new API call: the next usage report must replace, not merge
    // into, the previous call's cache counters (issue #441). Newer servers
    // also emit KvCacheRequest per call, which re-arms this flag per call.
    app.mark_stream_usage_call_boundary();
    app.thought_line_inserted = false;
    app.thinking_prefix_emitted = false;
    app.thinking_buffer.clear();
    app.rate_limit_pending_message = Some(PendingRemoteMessage {
        jarvis_voice: matches!(origin, MessageOrigin::JarvisVoice),
        content: retry_content,
        images,
        is_system,
        system_reminder,
        auto_retry,
        retry_attempts,
        retry_at: None,
    });
    app.autoreview_after_current_turn = !is_system;
    app.autojudge_after_current_turn = !is_system;
    remote.reset_call_output_tokens_seen();
    Ok(msg_id)
}

pub(in crate::tui::app) fn restore_prepared_remote_input(
    app: &mut App,
    prepared: input::PreparedInput,
) {
    crate::logging::info(&format!(
        "RECOVERY_DRAFT_RESTORED session_id={:?} request_id={:?} content_bytes={} images={}",
        app.remote_session_id,
        app.current_message_id,
        prepared.raw_input.len(),
        prepared.images.len()
    ));
    app.input = prepared.recovery_text().to_owned();
    app.cursor_pos = app.input.len();
    app.pending_images = prepared.images;
    app.pasted_contents = prepared.pasted_contents;
}

pub(in crate::tui::app) fn history_matches_pending_startup_prompt(app: &App) -> bool {
    if !app.submit_input_on_startup || !app.pending_images.is_empty() || app.input.trim().is_empty()
    {
        return false;
    }

    app.display_messages()
        .iter()
        .rev()
        .find(|message| message.role == "user")
        .is_some_and(|message| message.content == app.input)
}

/// Restore the visible user turn for a startup prompt that was sent before the
/// bootstrap History payload arrived. History replaces all display messages,
/// and the server does not emit a separate user-message event for this request.
pub(in crate::tui::app) fn restore_pending_startup_prompt_echo(app: &mut App) {
    let Some(prompt) = app.pending_startup_prompt_echo.take() else {
        return;
    };
    let already_visible = app
        .display_messages()
        .iter()
        .rev()
        .find(|message| message.role == "user")
        .is_some_and(|message| message.content == prompt);
    if !already_visible {
        app.push_display_message(DisplayMessage::user(prompt));
    }
}

pub(in crate::tui::app) async fn submit_prepared_remote_input(
    app: &mut App,
    remote: &mut RemoteConnection,
    prepared: input::PreparedInput,
) -> Result<()> {
    submit_prepared_input(app, remote, prepared, MessageOrigin::Runtime, None).await
}

pub(super) async fn submit_explicit_remote_input(
    app: &mut App,
    remote: &mut RemoteConnection,
    prepared: input::PreparedInput,
) -> Result<()> {
    submit_with_receipt_check(app, remote, prepared, None).await
}

pub(super) async fn submit_with_receipt_check(
    app: &mut App,
    remote: &mut RemoteConnection,
    prepared: input::PreparedInput,
    reconcile_turn: Option<String>,
) -> Result<()> {
    submit_prepared_input(
        app,
        remote,
        prepared,
        MessageOrigin::Composer,
        reconcile_turn,
    )
    .await
}

async fn submit_prepared_input(
    app: &mut App,
    remote: &mut RemoteConnection,
    prepared: input::PreparedInput,
    origin: MessageOrigin,
    reconcile_turn: Option<String>,
) -> Result<()> {
    if (!remote.has_loaded_history()
        || app.remote_model_switch_in_flight
        || app.auth_catalog_refresh_pending
        || app.submit_input_on_startup)
        && let Some(notice) = app.hosted_input_block()
    {
        app.hold_deferred_hosted_input(prepared, notice);
        return Ok(());
    }
    if app.remote_model_switch_in_flight || app.auth_catalog_refresh_pending {
        crate::logging::info(&format!(
            "RECOVERY_SUBMISSION_DEFERRED session_id={:?} request_id={:?} reason=model_setup content_bytes={} images={} replacing_pending={}",
            app.remote_session_id,
            app.current_message_id,
            prepared.expanded.len(),
            prepared.images.len(),
            app.pending_prompt_after_model_switch.is_some()
        ));
        app.pending_prompt_after_model_switch = Some(prepared);
        app.set_status_notice(if app.auth_catalog_refresh_pending {
            "Prompt queued until model setup completes"
        } else {
            "Prompt queued until model switch completes"
        });
        return Ok(());
    }

    // Submitting before the bootstrap History payload has been applied is racy:
    // the session-change branch of the History handler calls
    // `clear_display_messages()`, which wipes the user message we are about to
    // echo locally (the prompt appears to "vanish" while the server still
    // streams a reply against it). Hold the prompt and let
    // `process_remote_followups` dispatch it once history is loaded - the same
    // gating that startup auto-submit already relies on.
    if !remote.has_loaded_history() {
        crate::logging::info(&format!(
            "RECOVERY_SUBMISSION_DEFERRED session_id={:?} request_id={:?} reason=history content_bytes={} images={} replacing_pending={}",
            app.remote_session_id,
            app.current_message_id,
            prepared.expanded.len(),
            prepared.images.len(),
            app.pending_prompt_before_history.is_some()
        ));
        app.pending_prompt_before_history = Some(prepared);
        app.set_status_notice("Loading session...");
        return Ok(());
    }

    // Enter can run outside the follow-up loop while an older hosted daemon
    // still rejects messages. Keep its already-staged prompt and any newer
    // composer separate rather than silently replacing one with the other.
    if app.remote_server_has_update == Some(true)
        && let Some(delay) = hosted_reload_delay(app, remote)
    {
        if let Some(notice) = app.hosted_input_block() {
            app.hold_deferred_hosted_input(prepared, notice);
            return Ok(());
        }
        app.remote_queue_retry_not_before = Some(Instant::now() + delay);
        if app.pending_prompt_before_history.is_some() || app.has_queued_followups() {
            restore_prepared_remote_input(app, prepared);
            app.set_status_notice("Server is reloading. Kept the new message as a draft");
        } else {
            app.pending_prompt_before_history = Some(prepared);
            app.set_status_notice("Prompt queued until server reload finishes");
        }
        return Ok(());
    }

    if let Some(command) = input::extract_input_shell_command(&prepared.expanded) {
        submit_remote_input_shell(app, remote, prepared.raw_input, command.to_string()).await?;
        return Ok(());
    }

    app.commit_pending_streaming_assistant_message();
    if crate::tui::jarvis::always_on() {
        app.cancel_jarvis_speech();
    }
    app.clear_pending_fallback_offer();
    app.last_submitted_input = Some(prepared.recovery_text().to_owned());
    app.automatic_failover_targets.clear();
    app.automatic_failover_stopped = false;
    let echo_index = app.display_messages().len();
    app.push_display_message(DisplayMessage::user(prepared.raw_input.clone()));
    let (wire_content, attachments) = input::paste_attachment_payload(
        &prepared.raw_input,
        &prepared.expanded,
        &prepared.pasted_contents,
        remote.supports_file_attachments(),
    );
    if let Err(error) = begin_remote_send_with_attachments(
        app,
        remote,
        wire_content,
        prepared.images.clone(),
        attachments,
        prepared.expanded.clone(),
        false,
        None,
        false,
        0,
        origin,
        reconcile_turn,
    )
    .await
    {
        crate::logging::info(&format!(
            "RECOVERY_SUBMISSION_RESTORED session_id={:?} request_id={:?} content_bytes={} images={} queued={}",
            app.remote_session_id,
            app.current_message_id,
            prepared.expanded.len(),
            prepared.images.len(),
            app.queued_messages.len()
        ));
        app.remove_display_message(echo_index);
        app.restore_failover_payload(super::super::FallbackResendPayload {
            content: prepared.expanded,
            images: prepared.images,
            raw_input: app.last_submitted_input.clone(),
            is_system: false,
            system_reminder: None,
            auto_retry: false,
            retry_attempts: 0,
        });
        app.pasted_contents = prepared.pasted_contents;
        app.push_display_message(DisplayMessage::error(format!(
            "Failed to send message: {error}"
        )));
        app.set_status_notice("Message not sent; draft restored");
        return Ok(());
    }
    app.restore_stash_after_send();
    Ok(())
}

pub(in crate::tui::app) async fn route_prepared_input_to_new_remote_session(
    app: &mut App,
    remote: &mut RemoteConnection,
    prepared: input::PreparedInput,
) -> Result<()> {
    app.route_next_prompt_to_new_session = false;
    app.pending_split_startup_message = None;
    app.pending_split_prompt = Some(PendingSplitPrompt {
        content: prepared.expanded,
        images: prepared.images,
    });
    app.pending_split_model_override = None;
    app.pending_split_provider_key_override = None;
    app.pending_split_label = Some("Prompt".to_string());
    app.pending_split_started_at = Some(Instant::now());

    app.pending_split_request = false;
    if app.is_processing {
        app.set_status_notice("Prompt launching in new session");
        if let Err(error) = remote.split().await {
            let pending = app
                .pending_split_prompt
                .take()
                .map(|prompt| input::PreparedInput {
                    pasted_contents: Vec::new(),
                    raw_input: prepared.raw_input,
                    expanded: prompt.content,
                    images: prompt.images,
                });
            app.pending_split_model_override = None;
            app.pending_split_provider_key_override = None;
            app.pending_split_label = None;
            if let Some(prepared) = pending {
                restore_prepared_remote_input(app, prepared);
            }
            return Err(error);
        }
        return Ok(());
    }

    begin_remote_split_launch(app, "Prompt");
    if let Err(error) = remote.split().await {
        finish_remote_split_launch(app);
        let pending = app
            .pending_split_prompt
            .take()
            .map(|prompt| input::PreparedInput {
                pasted_contents: Vec::new(),
                raw_input: prepared.raw_input,
                expanded: prompt.content,
                images: prompt.images,
            });
        app.pending_split_model_override = None;
        app.pending_split_provider_key_override = None;
        app.pending_split_label = None;
        if let Some(prepared) = pending {
            restore_prepared_remote_input(app, prepared);
        }
        return Err(error);
    }
    Ok(())
}

pub(in crate::tui::app) fn begin_remote_split_launch(app: &mut App, label: &str) {
    app.is_processing = true;
    app.status = ProcessingStatus::Sending;
    app.status_detail = None;
    let started_at = Instant::now();
    app.pending_split_started_at = Some(started_at);
    app.processing_started = Some(started_at);
    app.last_stream_activity = Some(started_at);
    app.remote_resume_activity = None;
    app.reset_stream_metrics();
    app.thought_line_inserted = false;
    app.thinking_prefix_emitted = false;
    app.thinking_buffer.clear();
    app.current_message_id = None;
    app.set_status_notice(format!("{} launching", label));
}

pub(in crate::tui::app) fn finish_remote_split_launch(app: &mut App) {
    if !app.is_processing || app.current_message_id.is_some() {
        return;
    }
    if !matches!(app.status, ProcessingStatus::Sending) {
        return;
    }
    app.is_processing = false;
    app.status = ProcessingStatus::Idle;
    app.stream_message_ended = false;
    app.processing_started = None;
    app.clear_visible_turn_started();
    app.last_stream_activity = None;
    app.reset_stream_metrics();
    app.current_message_id = None;
}

pub(super) async fn submit_remote_input_shell(
    app: &mut App,
    remote: &mut RemoteConnection,
    raw_input: String,
    command: String,
) -> Result<()> {
    app.commit_pending_streaming_assistant_message();
    app.push_display_message(DisplayMessage::user(raw_input));

    if command.trim().is_empty() {
        app.push_display_message(DisplayMessage::system(
            "Shell command cannot be empty after !.",
        ));
        app.set_status_notice("Shell command is empty");
        return Ok(());
    }

    let request_id = remote.send_input_shell(command.clone()).await?;
    app.note_client_action(crate::serverless::gateway::client_view::Action::Shell);
    app.current_message_id = Some(request_id);
    app.is_processing = true;
    app.status = ProcessingStatus::Sending;
    app.status_detail = None;
    app.processing_started = Some(Instant::now());
    app.start_visible_turn();
    app.last_stream_activity = Some(Instant::now());
    app.remote_resume_activity = None;
    app.reset_stream_metrics();
    app.thought_line_inserted = false;
    app.thinking_prefix_emitted = false;
    app.thinking_buffer.clear();
    app.rate_limit_pending_message = None;
    remote.reset_call_output_tokens_seen();
    app.set_status_notice(format!(
        "Running remote shell: {}",
        crate::util::truncate_str(&command, 48)
    ));
    Ok(())
}

/// Stage a submitted turn for the remote tick loop when the app is attached to
/// a remote session, returning true when it took ownership of the turn.
///
/// Only the LOCAL run loop consumes `App::pending_turn`. Any path that reaches
/// `App::submit_input` while remote (a slash command that turned out not to be
/// one, an unknown skill fallback, a staged prompt) would otherwise set a flag
/// nobody dispatches, freezing the client in "Sending" forever. Queueing hands
/// the turn to `process_remote_followups`, which also echoes the user message.
pub(in crate::tui::app) fn stage_turn_for_remote_tick_loop(app: &mut App, input: &str) -> bool {
    if !app.is_remote {
        return false;
    }
    let images = app.take_pending_image_payloads();
    if app.is_processing && !app.queue_mode {
        input::stage_local_interleave(app, input.to_string(), images);
        return true;
    }
    input::stage_queued_payload(app, input.to_string(), images);
    true
}

#[cfg(test)]
mod ssh_slash_tests {
    use super::*;

    #[test]
    fn ssh_slash_capability_matrix_covers_entire_registry() {
        let matrix = include_str!("../../../../../../docs/ssh-slash-commands.md");
        for command in app_mod::registered_command_names() {
            assert!(
                matrix.contains(&format!("`{command}`")),
                "missing {command}"
            );
        }
    }

    include!("ssh/ssh_git_diff_test.rs");

    #[test]
    fn ssh_alternate_slash_input_uses_wire_dispatch_not_agent_prompt() {
        if app_mod::commands_dispatch::ssh_test_runs_in_child(
            "ssh_alternate_slash_input_uses_wire_dispatch_not_agent_prompt",
        ) {
            return;
        }
        let mut app = app_mod::tests::create_test_app();
        app.is_remote = true;
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            use tokio::io::AsyncBufReadExt;
            let mut remote = RemoteConnection::dummy();
            remote.mark_history_loaded();
            let mut peer = tokio::io::BufReader::new(remote.take_dummy_peer().unwrap());
            for (command, expected) in [
                ("/compact", "compact"),
                ("/rename remote title", "rename_session"),
                ("/memory on", "set_feature"),
                ("/model refresh", "refresh_models"),
                ("/git status", "input_shell"),
                ("/git  status", "input_shell"),
                ("/auth", "runtime_command"),
                ("/mode server-only-skill", "runtime_command"),
                ("/mode", "runtime_command"),
                ("/mode off", "runtime_command"),
                ("/refresh-model-list", "runtime_command"),
                ("/logout openai", "runtime_command"),
                ("/context", "runtime_command"),
                ("/overnight status", "runtime_command"),
                ("/acct hold claude:team 2h", "routing_intent"),
            ] {
                submit_remote_slash_input(
                    &mut app,
                    &mut remote,
                    input::PreparedInput {
                        pasted_contents: Vec::new(),
                        raw_input: command.to_string(),
                        expanded: command.to_string(),
                        images: Vec::new(),
                    },
                )
                .await
                .unwrap();
                let mut line = String::new();
                tokio::time::timeout(std::time::Duration::from_secs(1), peer.read_line(&mut line))
                    .await
                    .unwrap()
                    .unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["type"], expected, "{command}: {line}");
                if matches!(command, "/git status" | "/git  status") {
                    assert_eq!(request["command"], "git status --short --branch");
                }
                if command == "/logout openai" {
                    assert_eq!(request["command"], "logout");
                    assert_eq!(request["args"], serde_json::json!(["openai"]));
                }
                if command.split_whitespace().next() == Some("/mode") {
                    assert_eq!(request["command"], "mode");
                    assert!(
                        app.active_skill.is_none(),
                        "only server acknowledgement activates a mode"
                    );
                }
                assert!(!app.pending_turn);
            }
            let next_id = remote.next_request_id_for_test();
            let images = vec![("image/png".to_string(), "attachment".to_string())];
            submit_remote_slash_input(
                &mut app,
                &mut remote,
                input::PreparedInput {
                    pasted_contents: Vec::new(),
                    raw_input: "/local".to_string(),
                    expanded: "/local".to_string(),
                    images: images.clone(),
                },
            )
            .await
            .unwrap();
            assert_eq!(app.input, "/local");
            assert_eq!(app.pending_images, images);
            assert_eq!(remote.next_request_id_for_test(), next_id);
        });
    }

    #[test]
    fn ssh_poke_hotkey_controls_daemon_instead_of_local_todos() {
        if app_mod::commands_dispatch::ssh_test_runs_in_child(
            "ssh_poke_hotkey_controls_daemon_instead_of_local_todos",
        ) {
            return;
        }
        let mut app = app_mod::tests::create_test_app();
        app.is_remote = true;
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut remote = RemoteConnection::dummy();
            let peer = remote.take_dummy_peer().unwrap();
            let (reader, _writer) = peer.into_split();
            let mut reader = BufReader::new(reader);
            for (enabled, busy, args) in [
                (true, false, vec!["off"]),
                (true, true, vec!["off"]),
                (false, true, vec!["on"]),
                (false, false, vec![]),
            ] {
                app.auto_poke_incomplete_todos = enabled;
                app.is_processing = busy;
                app.handle_remote_key(KeyCode::Char('p'), KeyModifiers::CONTROL, &mut remote)
                    .await
                    .unwrap();
                let mut line = String::new();
                tokio::time::timeout(Duration::from_secs(1), reader.read_line(&mut line))
                    .await
                    .unwrap()
                    .unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["type"], "runtime_command");
                assert_eq!(request["command"], "poke");
                assert_eq!(request["args"], serde_json::json!(args));
                assert!(app.queued_messages.is_empty());
                assert_eq!(
                    app.auto_poke_incomplete_todos, enabled,
                    "wait for daemon acknowledgement"
                );
            }
        });
    }

    #[test]
    fn ssh_host_loop_and_usage_commands_send_structured_requests() {
        if app_mod::commands_dispatch::ssh_test_runs_in_child(
            "ssh_host_loop_and_usage_commands_send_structured_requests",
        ) {
            return;
        }
        let mut app = app_mod::tests::create_test_app();
        app.is_remote = true;
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut remote = RemoteConnection::dummy();
            let peer = remote.take_dummy_peer().unwrap();
            let (reader, _writer) = peer.into_split();
            let mut reader = BufReader::new(reader);
            for (input, command, args) in [
                ("/config view", "config", vec!["view"]),
                ("/fast default off", "fast_default", vec!["off"]),
                ("/open README.md", "open", vec!["README.md"]),
                ("/poke status", "poke", vec!["status"]),
                ("/improve plan", "improve", vec!["plan"]),
                ("/refactor stop", "refactor", vec!["stop"]),
                ("/fix", "fix", vec![]),
                ("/usage", "ssh_account", vec!["usage"]),
                (
                    "/reset usage limits openai",
                    "ssh_account",
                    vec!["reset", "usage", "limits", "openai"],
                ),
            ] {
                submit_remote_slash_input(
                    &mut app,
                    &mut remote,
                    input::PreparedInput {
                        pasted_contents: Vec::new(),
                        raw_input: input.into(),
                        expanded: input.into(),
                        images: Vec::new(),
                    },
                )
                .await
                .unwrap();
                let mut line = String::new();
                tokio::time::timeout(Duration::from_secs(1), reader.read_line(&mut line))
                    .await
                    .unwrap()
                    .unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["type"], "runtime_command", "{input}");
                assert_eq!(request["command"], command, "{input}");
                assert_eq!(request["args"], serde_json::json!(args), "{input}");
                assert!(app.pending_prompt_before_history.is_none(), "{input}");
                assert!(!app.pending_turn, "{input}");
            }
        });
    }

    #[test]
    fn ssh_registered_unimplemented_command_fails_closed_but_skills_reach_server() {
        if app_mod::commands_dispatch::ssh_test_runs_in_child(
            "ssh_registered_unimplemented_command_fails_closed_but_skills_reach_server",
        ) {
            return;
        }
        let mut app = app_mod::tests::create_test_app();
        app.is_remote = true;
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let mut remote = RemoteConnection::dummy();
            // No history makes normal remote prompts queue without a wire
            // send, providing a direct distinction from rejected commands.
            for (command, expected) in [
                ("/desktop", "SSH"),
                ("/workspace", "SSH"),
                ("/ssh other-host", "SSH"),
                ("/onboarding-sim", "Unknown command '/onboarding-sim'"),
                ("/update-rehearsal", "Unknown command '/update-rehearsal'"),
                ("/subscription status", "Unknown command '/subscription'"),
            ] {
                let next_id = remote.next_request_id_for_test();
                submit_remote_slash_input(
                    &mut app,
                    &mut remote,
                    input::PreparedInput {
                        pasted_contents: Vec::new(),
                        raw_input: command.to_string(),
                        expanded: command.to_string(),
                        images: Vec::new(),
                    },
                )
                .await
                .unwrap();
                assert!(app.pending_prompt_before_history.is_none(), "{command}");
                assert_eq!(remote.next_request_id_for_test(), next_id);
                assert!(
                    app.display_messages()
                        .last()
                        .unwrap()
                        .content
                        .contains(expected),
                    "{command}"
                );
            }
            for command in [
                "/future remote skill /context",
                "/home/vm/notes",
                "/improve-custom-skill",
                "/plan-custom-skill",
                "/refactor-custom-skill",
            ] {
                submit_remote_slash_input(
                    &mut app,
                    &mut remote,
                    input::PreparedInput {
                        pasted_contents: Vec::new(),
                        raw_input: command.to_string(),
                        expanded: command.to_string(),
                        images: Vec::new(),
                    },
                )
                .await
                .unwrap();
                assert_eq!(
                    app.pending_prompt_before_history.take().unwrap().expanded,
                    command
                );
                assert!(!app.pending_turn);
            }
        });
    }
}
