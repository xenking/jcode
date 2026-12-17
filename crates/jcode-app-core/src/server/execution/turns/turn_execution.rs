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
    let (result, _) = MessageTurn::new(content, images, system_reminder)
        .with_provenance(None, queued_client_id, attachment_data)
        .attempt(agent, lease, event_tx)
        .await;
    let model = super::turn_failover::capture_transcript_model(agent);
    agent.finish_transcript_turn_observed(result.as_ref().err(), model);
    result
}

pub(super) struct MessageTurn<'a> {
    content: &'a str,
    images: Vec<(String, String)>,
    system_reminder: Option<String>,
    display_role: Option<crate::session::StoredDisplayRole>,
    queued_client_id: Option<Vec<String>>,
    attachment_data: Option<jcode_session_types::MessageAttachments>,
}

impl<'a> MessageTurn<'a> {
    pub(super) fn new(
        content: &'a str,
        images: Vec<(String, String)>,
        system_reminder: Option<String>,
    ) -> Self {
        Self {
            content,
            images,
            system_reminder,
            display_role: None,
            queued_client_id: None,
            attachment_data: None,
        }
    }

    pub(super) fn with_provenance(
        mut self,
        display_role: Option<crate::session::StoredDisplayRole>,
        queued_client_id: Option<Vec<String>>,
        attachment_data: Option<jcode_session_types::MessageAttachments>,
    ) -> Self {
        self.display_role = display_role;
        self.queued_client_id = queued_client_id;
        self.attachment_data = attachment_data;
        self
    }

    pub(super) fn pending_tokens(&self, agent: &Agent) -> usize {
        crate::mcp::budget::estimate_tokens(self.content)
            .saturating_add(
                self.system_reminder
                    .as_deref()
                    .map_or(0, crate::mcp::budget::estimate_tokens),
            )
            .saturating_add(estimated_image_tokens(agent, &self.images))
    }

    /// A routing block occurs before the input reaches the transcript.
    /// Return the intact input so a later route can admit it exactly once.
    pub(super) async fn attempt(
        self,
        agent: &mut Agent,
        lease: &crate::agent::TurnLease,
        event_tx: mpsc::UnboundedSender<ServerEvent>,
    ) -> (Result<()>, Option<Self>) {
        if let Err(error) = agent.validate_server_turn(lease) {
            return (Err(error), None);
        }
        use super::route_pins::{self, PinFailure};
        match route_pins::effective(agent.session_id()) {
            Ok(Some(pin)) => {
                let result = Box::pin(route_pins::run_pinned(agent, &pin, async move |agent| {
                    Box::pin(self.run_admitted(agent, lease, event_tx)).await
                }))
                .await;
                return (result, None);
            }
            Ok(None) => agent.clear_pinned_provider(),
            Err(error) => return (Err(PinFailure(error).into()), None),
        }
        let tokens = self.pending_tokens(agent);
        match super::routing_turn::before_turn(agent, &event_tx, tokens).await {
            Ok(super::routing_turn::RoutingAdmission::Ready) => {
                (self.run_admitted(agent, lease, event_tx).await, None)
            }
            Ok(super::routing_turn::RoutingAdmission::Cancelled) => (Ok(()), None),
            Err(error) => (Err(error), Some(self)),
        }
    }

    pub(super) async fn run_admitted(
        self,
        agent: &mut Agent,
        lease: &crate::agent::TurnLease,
        event_tx: mpsc::UnboundedSender<ServerEvent>,
    ) -> Result<()> {
        let session_id = agent.session_id().to_string();
        let result = agent
            .run_reserved_streaming_mpsc(
                lease,
                self.content,
                self.images,
                self.system_reminder,
                event_tx,
                self.display_role,
                self.queued_client_id,
                self.attachment_data,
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
