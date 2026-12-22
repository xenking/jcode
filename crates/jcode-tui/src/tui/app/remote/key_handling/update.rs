use super::*;

pub(super) async fn handle_lifecycle_control(
    app: &mut App,
    remote: &mut RemoteConnection,
    input: &str,
) -> Result<bool> {
    match input {
        "/cancel-rollout" => {
            if let Some(hold) = app.rollout_hold.as_ref().filter(|hold| hold.cancellable) {
                remote.cancel_rollout(hold.rollout_id.clone()).await?;
                app.set_status_notice("Rollout cancellation requested");
            } else {
                app.set_status_notice("No cancellable rollout is holding this session");
            }
        }
        "/finish-now" => {
            if app.is_processing {
                remote.finish_now().await?;
                app.set_status_notice("Finishing the turn with a summary");
            } else {
                app.set_status_notice("No active turn to finish");
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}

pub(in crate::tui::app) fn handle_remote_char_input(app: &mut App, c: char) {
    input::handle_text_input(app, &c.to_string());
}

pub(in crate::tui::app) async fn send_interleave_now(
    app: &mut App,
    content: String,
    images: Vec<(String, String)>,
    remote: &mut RemoteConnection,
) {
    send_queued_prompt(
        app,
        content,
        images,
        crate::protocol::QueuedPromptMode::Steer,
        remote,
    )
    .await;
}

pub(in crate::tui::app) async fn send_queued_prompt(
    app: &mut App,
    content: String,
    images: Vec<(String, String)>,
    mode: crate::protocol::QueuedPromptMode,
    remote: &mut RemoteConnection,
) {
    send_queued_prompt_with_attachments(
        app,
        content.clone(),
        images,
        Vec::new(),
        content,
        mode,
        remote,
    )
    .await;
}

pub(in crate::tui::app) async fn send_prepared_queued_prompt(
    app: &mut App,
    prepared: input::PreparedInput,
    mode: crate::protocol::QueuedPromptMode,
    remote: &mut RemoteConnection,
) {
    let (content, attachments) = input::paste_attachment_payload(
        &prepared.raw_input,
        &prepared.expanded,
        &prepared.pasted_contents,
        remote.supports_file_attachments(),
    );
    send_queued_prompt_with_attachments(
        app,
        content,
        prepared.images,
        attachments,
        prepared.expanded,
        mode,
        remote,
    )
    .await;
}

async fn send_queued_prompt_with_attachments(
    app: &mut App,
    content: String,
    images: Vec<(String, String)>,
    attachments: Vec<jcode_session_types::Attachment>,
    fallback_content: String,
    mode: crate::protocol::QueuedPromptMode,
    remote: &mut RemoteConnection,
) {
    if content.trim().is_empty() && images.is_empty() && attachments.is_empty() {
        return;
    }
    let prompt = crate::protocol::QueuedPrompt {
        client_id: crate::id::new_id("prompt"),
        content: content.clone(),
        images: images.clone(),
        attachments,
        active_skill: None,
        mode,
        editing: false,
    };
    match remote.queue_prompt(prompt.clone()).await {
        Err(e) => {
            if app.hosted_input_guard() {
                app.hold_hosted_input(fallback_content, images);
            } else {
                app.restore_failover_payload(app_mod::FallbackResendPayload {
                    content: fallback_content,
                    images,
                    is_system: false,
                    system_reminder: None,
                    auto_retry: false,
                    retry_attempts: 0,
                    raw_input: None,
                });
            }
            app.push_display_message(DisplayMessage::error(format!(
                "Failed to queue prompt: {}",
                e
            )));
        }
        Ok(id) => {
            app.pending_queue_requests.push((id, Some(prompt)));
            app.set_status_notice(match mode {
                crate::protocol::QueuedPromptMode::Steer => "Queued: steer",
                crate::protocol::QueuedPromptMode::AfterYield => "Queued: after yield",
                crate::protocol::QueuedPromptMode::Queue => "Queued: queue",
            });
            app.restore_stash_after_send();
        }
    }
}

pub(in crate::tui::app) async fn handle_remote_update_command(
    app: &mut App,
    remote: &mut RemoteConnection,
    explicit_channel: Option<crate::config::UpdateChannel>,
) -> Result<()> {
    if crate::tui::is_ssh_remote() {
        app.set_status_notice("Update the client and SSH server separately, then reconnect");
        return Ok(());
    }
    if explicit_channel.is_none() {
        reload_stale_remote_server_before_update(app, remote).await?;
    }

    let session_id = app
        .remote_session_id
        .clone()
        .unwrap_or_else(|| crate::id::new_id("ses"));
    app.start_background_client_update_with_channel(session_id, explicit_channel);
    Ok(())
}

pub(in crate::tui::app) async fn reload_stale_remote_server_before_update(
    app: &mut App,
    remote: &mut RemoteConnection,
) -> Result<bool> {
    if app.remote_server_has_update != Some(true) {
        return Ok(false);
    }

    app.append_reload_message("Reloading stale server before checking for client updates...");
    remote.reload().await?;
    Ok(true)
}
