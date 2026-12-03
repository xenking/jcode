//! Execute reserved turns with server routing and completion accounting.

use crate::agent::Agent;
use crate::protocol::ServerEvent;
use anyhow::Result;
use tokio::sync::mpsc;

/// Execute only with this runtime's non-cloneable turn reservation.
#[expect(
    clippy::too_many_arguments,
    reason = "Carry message payload and turn lease through the streaming boundary"
)]
pub(super) async fn process_reserved_message_streaming_mpsc(
    agent: &mut Agent,
    lease: &crate::agent::TurnLease,
    content: &str,
    images: Vec<(String, String)>,
    system_reminder: Option<String>,
    event_tx: mpsc::UnboundedSender<ServerEvent>,
    queued_client_id: Option<Vec<String>>,
    attachment_data: Option<jcode_session_types::MessageAttachments>,
) -> Result<()> {
    process_reserved_message_with_role(
        agent,
        lease,
        content,
        images,
        system_reminder,
        event_tx,
        None,
        queued_client_id,
        attachment_data,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "Carry turn lease and input provenance through the streaming boundary"
)]
pub(super) async fn process_reserved_message_with_role(
    agent: &mut Agent,
    lease: &crate::agent::TurnLease,
    content: &str,
    images: Vec<(String, String)>,
    system_reminder: Option<String>,
    event_tx: mpsc::UnboundedSender<ServerEvent>,
    display_role: Option<crate::session::StoredDisplayRole>,
    queued_client_id: Option<Vec<String>>,
    attachment_data: Option<jcode_session_types::MessageAttachments>,
) -> Result<()> {
    agent.validate_server_turn(lease)?;
    let session_id = agent.session_id().to_string();
    let pending_tokens = crate::mcp::budget::estimate_tokens(content)
        .saturating_add(
            system_reminder
                .as_deref()
                .map_or(0, crate::mcp::budget::estimate_tokens),
        )
        .saturating_add(estimated_image_tokens(agent, &images));
    if matches!(
        super::routing_turn::before_turn(agent, &event_tx, pending_tokens).await?,
        super::routing_turn::RoutingAdmission::Cancelled
    ) {
        return Ok(());
    }
    let result = agent
        .run_reserved_streaming_mpsc(
            lease,
            content,
            images,
            system_reminder,
            event_tx,
            display_role,
            queued_client_id,
            attachment_data,
        )
        .await;
    if result.is_ok() {
        super::routing_turn::after_turn(agent);
        crate::runtime_memory_log::emit_event(
            crate::runtime_memory_log::RuntimeMemoryLogEvent::new(
                "turn_completed",
                "message_turn_finished",
            )
            .with_session_id(session_id)
            .force_attribution(),
        );
        crate::process_memory::release_retained_heap_debounced(
            "server_turn_completed",
            std::time::Duration::from_secs(30),
        );
    }
    result
}

fn estimated_image_tokens(agent: &Agent, images: &[(String, String)]) -> usize {
    use crate::compaction::{TokenFamily, content_token_estimate};
    use crate::message::ContentBlock;

    let family = TokenFamily::from_model(&agent.provider_model());
    images.iter().fold(0usize, |total, (media_type, data)| {
        // The estimator only reads the PNG header, never the image body.
        total.saturating_add(content_token_estimate(
            family,
            &[ContentBlock::Image {
                media_type: media_type.clone(),
                data: data.get(..32).unwrap_or_default().into(),
            }],
        ))
    })
}
