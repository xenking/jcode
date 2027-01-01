use super::Agent;
use crate::logging;
use crate::message::{ContentBlock, Role, ToolCall, ToolDefinition};
use crate::protocol::ServerEvent;
use crate::session::StoredDisplayRole;
use jcode_agent_runtime::{
    InterruptSignal, SoftInterruptMessage, SoftInterruptQueue, SoftInterruptSource,
};
use std::ops::ControlFlow::{self, Break, Continue};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// Bound by the runtime that owns the roster. None means this is not a
/// swarm-capable root or its live worker count is temporarily unavailable.
type ActiveWorkers = Box<dyn Fn() -> Option<usize> + Send + Sync>;

/// Per reservation, not per provider request or per session. A route retry
/// keeps the same timer, but idle time between user turns never counts.
pub(crate) struct SwarmNudge {
    started: tokio::time::Instant,
    active_workers: OnceLock<ActiveWorkers>,
    sent: AtomicBool,
}

impl Default for SwarmNudge {
    fn default() -> Self {
        Self {
            started: tokio::time::Instant::now(),
            active_workers: OnceLock::new(),
            sent: AtomicBool::new(false),
        }
    }
}

impl SwarmNudge {
    pub(crate) fn watch(&self, count: impl Fn() -> Option<usize> + Send + Sync + 'static) {
        self.active_workers.get_or_init(|| Box::new(count));
    }

    fn take_if_due(&self, session_id: &str, tools: &[ToolDefinition]) -> bool {
        if self.sent.load(Ordering::Relaxed)
            || self.started.elapsed() < Duration::from_secs(5 * 60)
            || !tools.iter().any(|tool| tool.name == "swarm")
        {
            return false;
        }
        let active = match self.active_workers.get() {
            Some(count) => count(),
            None if crate::server_spawn::on_demand_server_spawner_registered() => {
                crate::server::standalone_active_workers(session_id)
            }
            None => None,
        };
        active.is_some_and(|n| n < 2) && !self.sent.swap(true, Ordering::Relaxed)
    }
}

fn frozen_snapshot_memory_profile(
    (tool_count, tool_bytes): (usize, usize),
    (agents_md_bytes, skill_count, skill_bytes): (usize, usize, usize),
) -> serde_json::Value {
    // Serialized schemas are an attribution proxy, not an allocation bound or
    // capacity. The prompt strings report capacity without copying their text.
    serde_json::json!({
        "locked_tools_count": tool_count,
        "locked_tools_json_bytes": tool_bytes,
        "agents_md_snapshot_capacity_bytes": agents_md_bytes,
        "prompt_skills_snapshot_count": skill_count,
        "prompt_skills_snapshot_capacity_bytes": skill_bytes,
    })
}

fn soft_interrupt_session_display_role(source: SoftInterruptSource) -> Option<StoredDisplayRole> {
    match source {
        SoftInterruptSource::User => None,
        SoftInterruptSource::JarvisUser => Some(StoredDisplayRole::JarvisUser),
        SoftInterruptSource::System => Some(StoredDisplayRole::System),
        SoftInterruptSource::FileActivity => Some(StoredDisplayRole::FileActivity),
        SoftInterruptSource::BackgroundTask => Some(StoredDisplayRole::BackgroundTask),
        SoftInterruptSource::SwarmImages => Some(StoredDisplayRole::Swarm),
        SoftInterruptSource::AutomaticWake(kind) => {
            Some(StoredDisplayRole::AutomaticWake(kind.into()))
        }
    }
}

fn soft_interrupt_protocol_display_role(source: SoftInterruptSource) -> Option<String> {
    soft_interrupt_session_display_role(source).map(StoredDisplayRole::wire_name)
}

#[derive(PartialEq, Eq)]
pub(super) enum InputImageOrigin {
    Attached,
    Forwarded,
}

fn soft_interrupt_blocks(content: &str, images: Vec<(String, String)>) -> Vec<ContentBlock> {
    let mut blocks: Vec<_> = images
        .into_iter()
        .map(|(media_type, data)| ContentBlock::attachment(media_type, data))
        .collect();
    if !content.is_empty() {
        blocks.push(ContentBlock::Text {
            text: content.to_owned(),
            cache_control: None,
        });
    }
    blocks
}

#[derive(Debug, Clone)]
pub(super) struct InjectedSoftInterrupt {
    pub(super) content: String,
    pub(super) source: SoftInterruptSource,
    author: Option<jcode_session_types::MessageAuthor>,
    timestamp_ms: Option<i64>,
    image_ids_event: Option<ServerEvent>,
    /// Caller ids of the queued messages combined into this injection, in
    /// queue order. Messages queued without an id contribute nothing.
    pub(super) client_ids: Vec<String>,
}

pub(super) enum NoToolCallOutcome {
    Break,
    ContinueWithoutEvent,
    ContinueWithSoftInterrupt {
        injected: Vec<InjectedSoftInterrupt>,
        point: &'static str,
    },
}

pub(super) enum PostToolInterruptOutcome {
    NoInterrupt,
    SoftInterrupt {
        injected: Vec<InjectedSoftInterrupt>,
        point: &'static str,
    },
}

impl Agent {
    pub fn restore_persisted_soft_interrupts(&self) -> usize {
        let Ok(_delivery) = crate::turn_activity::global().admit_queue_delivery(self.session_id())
        else {
            return 0;
        };
        let Ok(mut queue) = self.soft_interrupt_queue.lock() else {
            logging::warn(&format!(
                "Failed to restore soft interrupts for {} because queue lock was poisoned",
                self.session_id()
            ));
            return 0;
        };
        let restored = match crate::soft_interrupt_store::load(self.session_id()) {
            Ok(items) => items,
            Err(err) => {
                logging::warn(&format!(
                    "Failed to restore persisted soft interrupts for {}: {}",
                    self.session_id(),
                    err
                ));
                return 0;
            }
        };

        if restored.is_empty() {
            return 0;
        }

        let receipts = self
            .session
            .iter_messages()
            .filter_map(|message| message.id.strip_prefix("queued:"))
            .map(serde_json::from_str::<Vec<String>>)
            .collect::<std::result::Result<Vec<_>, _>>();
        let delivered: std::collections::HashSet<String> = match receipts {
            Ok(receipts) => receipts.into_iter().flatten().collect(),
            Err(error) => {
                logging::warn(&format!(
                    "Cannot restore queued prompts for {} with invalid delivery receipts: {error}",
                    self.session_id()
                ));
                return 0;
            }
        };
        let mut restored_count = 0;
        {
            for item in restored {
                if item.client_id.as_ref().is_some_and(|id| {
                    delivered.contains(id)
                        || queue
                            .iter()
                            .any(|queued| queued.client_id.as_ref() == Some(id))
                }) {
                    continue;
                }
                queue.push(item);
                restored_count += 1;
            }
            if let Err(err) = crate::soft_interrupt_store::overwrite(self.session_id(), &queue) {
                logging::warn(&format!(
                    "Failed to persist restored queue for {}: {}",
                    self.session_id(),
                    err
                ));
            }
        }

        logging::info(&format!(
            "Restored {} persisted soft interrupt(s) for session {}",
            restored_count,
            self.session_id()
        ));
        restored_count
    }

    pub fn persist_soft_interrupt_snapshot(&self) {
        if self.session.is_ephemeral() {
            return;
        }
        let pending = match self.soft_interrupt_queue.lock() {
            Ok(queue) => queue,
            Err(_) => {
                logging::warn(&format!(
                    "Failed to snapshot soft interrupts for {} because queue lock was poisoned",
                    self.session_id()
                ));
                return;
            }
        };

        if let Err(err) = crate::soft_interrupt_store::overwrite(self.session_id(), &pending) {
            logging::warn(&format!(
                "Failed to persist {} soft interrupt(s) for {}: {}",
                pending.len(),
                self.session_id(),
                err
            ));
        }
    }

    /// Add a swarm alert to be injected into the next turn
    pub fn push_alert(&mut self, alert: String) {
        self.pending_alerts.push(alert);
    }

    /// Take all pending alerts (clears the queue)
    pub fn take_alerts(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_alerts)
    }

    /// Queue a soft interrupt message to be injected at the next safe point.
    /// This method can be called even while the agent is processing (uses separate lock).
    pub fn queue_soft_interrupt(
        &self,
        content: String,
        images: Vec<(String, String)>,
        urgent: bool,
        source: SoftInterruptSource,
    ) {
        self.queue_soft_interrupt_with_id(content, images, urgent, source, None);
    }

    /// Like [`queue_soft_interrupt`](Self::queue_soft_interrupt), with an
    /// opaque caller id echoed back in `SoftInterruptInjected`.
    pub fn queue_soft_interrupt_with_id(
        &self,
        content: String,
        images: Vec<(String, String)>,
        urgent: bool,
        source: SoftInterruptSource,
        client_id: Option<String>,
    ) {
        let Ok(_delivery) = crate::turn_activity::global().admit_queue_delivery(self.session_id())
        else {
            return;
        };
        let content_bytes = content.len();
        let content_chars = content.chars().count();
        let image_count = images.len();
        if let Ok(mut queue) = self.soft_interrupt_queue.lock() {
            let pending_before = queue.len();
            queue.push(SoftInterruptMessage {
                attachments: Vec::new(),
                active_skill: None,
                system_reminder: None,
                content,
                images,
                urgent,
                source,
                author: None,
                mode: jcode_agent_runtime::QueuedMessageMode::Steer,
                client_id,
                editing_by: None,
            });
            logging::info(&format!(
                "AGENT_SOFT_INTERRUPT_QUEUE_PUSH session={} source={:?} urgent={} content_bytes={} content_chars={} image_count={} pending_before={} pending_after={}",
                self.session_id(),
                source,
                urgent,
                content_bytes,
                content_chars,
                image_count,
                pending_before,
                queue.len()
            ));
            drop(queue);
            crate::incoming_message::bind(self.session_id(), &self.soft_interrupt_queue);
            crate::incoming_message::notify_if_user(self.session_id(), source);
        } else {
            logging::warn(&format!(
                "AGENT_SOFT_INTERRUPT_QUEUE_PUSH_FAILED session={} source={:?} urgent={} content_bytes={} content_chars={} image_count={} reason=queue_lock_poisoned",
                self.session_id(),
                source,
                urgent,
                content_bytes,
                content_chars,
                image_count
            ));
        }
    }

    /// Get a handle to the soft interrupt queue.
    /// The server can use this to queue interrupts without holding the agent lock.
    pub fn soft_interrupt_queue(&self) -> SoftInterruptQueue {
        Arc::clone(&self.soft_interrupt_queue)
    }

    pub(crate) fn has_queued_soft_interrupt(&self, client_id: &str) -> bool {
        self.soft_interrupt_queue.lock().is_ok_and(|queue| {
            queue
                .iter()
                .any(|message| message.client_id.as_deref() == Some(client_id))
        })
    }

    /// Get a handle to the background tool signal.
    /// The server can use this to signal "move tool to background" without holding the agent lock.
    pub fn background_tool_signal(&self) -> InterruptSignal {
        self.background_tool_signal.clone()
    }

    pub fn graceful_shutdown_signal(&self) -> InterruptSignal {
        self.graceful_shutdown.clone()
    }

    pub fn request_graceful_shutdown(&self) {
        self.graceful_shutdown.fire();
    }

    pub(super) fn is_graceful_shutdown(&self) -> bool {
        self.graceful_shutdown.is_set()
    }

    /// Check if there are pending soft interrupts
    pub fn has_soft_interrupts(&self) -> bool {
        self.soft_interrupt_queue
            .lock()
            .map(|q| {
                q.iter()
                    .any(|message| message.mode == jcode_agent_runtime::QueuedMessageMode::Steer)
            })
            .unwrap_or(false)
    }

    /// Check if there's an urgent soft interrupt that should skip remaining tools
    pub fn has_urgent_interrupt(&self) -> bool {
        self.soft_interrupt_queue
            .lock()
            .map(|q| q.iter().any(|m| m.urgent && self.can_inject_steer(m)))
            .unwrap_or(false)
    }

    /// Get count of queued soft interrupts
    pub fn soft_interrupt_count(&self) -> usize {
        self.soft_interrupt_queue
            .lock()
            .map(|q| q.len())
            .unwrap_or(0)
    }

    /// Get count of pending alerts
    pub fn pending_alert_count(&self) -> usize {
        self.pending_alerts.len()
    }

    /// Get pending alerts (for debug visibility)
    pub fn pending_alerts_preview(&self) -> Vec<String> {
        self.pending_alerts
            .iter()
            .take(10)
            .map(|s| {
                if s.len() > 100 {
                    format!("{}...", crate::util::truncate_str(s, 100))
                } else {
                    s.clone()
                }
            })
            .collect()
    }

    /// Get comprehensive debug info about agent internal state
    pub fn debug_info(&self) -> serde_json::Value {
        serde_json::json!({
            "provider": self.provider.name(),
            "model": self.provider.model(),
            "provider_session_id": self.provider_session_id,
            "last_upstream_provider": self.last_upstream_provider,
            "last_connection_type": self.last_connection_type,
            "active_skill": self.active_skill,
            "allowed_tools": self.allowed_tools,
            "disabled_tools": self.disabled_tools,
            "session": {
                "id": self.session.id(),
                "is_canary": self.session.is_canary(),
                "model": self.session.model(),
                "working_dir": self.session.working_dir(),
                "message_count": self.session.message_count(),
            },
            "interrupts": {
                "soft_interrupt_count": self.soft_interrupt_count(),
                "has_urgent": self.has_urgent_interrupt(),
                "pending_alert_count": self.pending_alert_count(),
                "soft_interrupts": self.soft_interrupts_preview(),
                "pending_alerts": self.pending_alerts_preview(),
            },
            "cache_tracker": {
                "turn_count": self.cache_tracker.turn_count(),
                "had_violation": self.cache_tracker.had_violation(),
            },
            "features": {
                "memory_enabled": self.memory_enabled,
            },
            "token_usage": self.last_usage.debug_json(),
        })
    }

    pub fn debug_memory_profile(&self) -> serde_json::Value {
        let process = crate::process_memory::snapshot_with_source("agent:memory");
        let soft_interrupt_text_bytes: usize = self
            .soft_interrupt_queue
            .lock()
            .map(|queue| queue.iter().map(|msg| msg.content.len()).sum())
            .unwrap_or(0);
        let pending_alert_text_bytes: usize =
            self.pending_alerts.iter().map(|alert| alert.len()).sum();

        serde_json::json!({
            "process": process,
            "session": self.session.debug_memory_profile(),
            "interrupts": {
                "soft_interrupt_count": self.soft_interrupt_count(),
                "soft_interrupt_text_bytes": soft_interrupt_text_bytes,
                "pending_alert_count": self.pending_alert_count(),
                "pending_alert_text_bytes": pending_alert_text_bytes,
            },
            "agent": {
                "frozen_snapshots": frozen_snapshot_memory_profile(
                    self.tool_lock.memory_metrics(),
                    self.prompt.memory_metrics(),
                ),
                "memory_enabled": self.memory_enabled,
                "allowed_tools_count": self.allowed_tools.as_ref().map(|tools| tools.len()),
                "disabled_tools_count": self.disabled_tools.len(),
                "tool_call_ids": self.tool_call_ids.len(),
                "tool_result_ids": self.tool_result_ids.len(),
                "last_usage": self.last_usage.debug_json(),
            }
        })
    }

    /// Get soft interrupt previews (for debug visibility)
    pub fn soft_interrupts_preview(&self) -> Vec<(String, bool)> {
        self.soft_interrupt_queue
            .lock()
            .map(|q| {
                q.iter()
                    .take(10)
                    .map(|m| {
                        let preview = if m.content.len() > 100 {
                            format!("{}...", crate::util::truncate_str(&m.content, 100))
                        } else {
                            m.content.clone()
                        };
                        (preview, m.urgent)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// What a turn's safe point does with the queue, for tests outside the
    /// agent module. Returns the number of injected groups.
    #[cfg(test)]
    pub(crate) fn inject_soft_interrupts_at_safe_point(&mut self) -> usize {
        self.inject_soft_interrupts().len()
    }

    fn can_inject_steer(&self, message: &SoftInterruptMessage) -> bool {
        message.editing_by.is_none()
            && message.mode == jcode_agent_runtime::QueuedMessageMode::Steer
            && message
                .active_skill
                .as_ref()
                .is_none_or(|name| self.current_skills_snapshot().get(name).is_some())
    }

    pub(super) fn inject_soft_interrupts(&mut self) -> Vec<InjectedSoftInterrupt> {
        self.inject_before_tools(&[])
            .continue_value()
            .unwrap_or_default()
    }

    /// Check priority, close unstarted tool calls and record the steering
    /// message in one queue transaction. Send now, Delay and Hold can race
    /// the boundary. Break leaves delivery to the next turn. Continue
    /// carries only the inputs actually committed to this turn.
    pub(super) fn inject_before_tools(
        &mut self,
        unstarted: &[ToolCall],
    ) -> ControlFlow<(), Vec<InjectedSoftInterrupt>> {
        // A cancelled turn never makes another request. Injecting now would
        // put the user's next prompt into history with no reply, and the
        // client would treat it as delivered. Esc after typing a follow-up
        // must stop this turn and run that prompt, so leave it queued: the
        // client recovers it and sends it as the next turn.
        if self.is_graceful_shutdown() {
            if self.has_soft_interrupts() {
                logging::info(&format!(
                    "AGENT_SOFT_INTERRUPT_INJECT_SKIPPED_CANCELLED session={} pending_count={}",
                    self.session_id(),
                    self.soft_interrupt_count()
                ));
            }
            return Break(());
        }
        let queue_handle = self.soft_interrupt_queue.clone();
        let mut queue = match queue_handle.lock() {
            Ok(queue) => queue,
            Err(_) => {
                logging::warn(&format!(
                    "AGENT_SOFT_INTERRUPT_INJECT_LOCK_FAILED session={}",
                    self.session_id()
                ));
                return Continue(Vec::new());
            }
        };
        // Send now commits the new mode before signalling cancellation.
        // A tool boundary between the two must not launch new work or
        // consume the selected prompt as ordinary steering.
        if self.is_graceful_shutdown()
            || queue.iter().any(|m| {
                m.urgent
                    && m.source == SoftInterruptSource::User
                    && m.client_id.is_some()
                    && m.editing_by.is_none()
                    && m.mode == jcode_agent_runtime::QueuedMessageMode::AfterYield
            })
        {
            return Break(());
        }
        if queue.is_empty()
            || (!unstarted.is_empty()
                && !queue.iter().any(|m| m.urgent && self.can_inject_steer(m)))
        {
            return Continue(Vec::new());
        }
        let previous_queue = queue.clone();
        let initial_message_count = self.session.message_count();
        let initial_active_skill = self.active_skill.clone();
        let initial_pinned_skills = self.session.pinned_skill_names().to_vec();
        let messages: Vec<SoftInterruptMessage> = {
            logging::info(&format!(
                "AGENT_SOFT_INTERRUPT_INJECT_DRAIN session={} pending_count={} urgent_count={} total_content_bytes={}",
                self.session_id(),
                queue.len(),
                queue.iter().filter(|message| message.urgent).count(),
                queue
                    .iter()
                    .map(|message| message.content.len())
                    .sum::<usize>()
            ));
            let (steering, waiting): (Vec<_>, Vec<_>) = queue.drain(..).partition(|message| {
                (unstarted.is_empty() || message.urgent) && self.can_inject_steer(message)
            });
            *queue = waiting;
            steering
        };
        if messages.is_empty() {
            return Continue(Vec::new());
        }
        for call in unstarted {
            self.add_message(
                Role::User,
                vec![ContentBlock::ToolResult {
                    tool_use_id: call.id.clone(),
                    content: "[Skipped: user interrupted]".to_owned(),
                    is_error: Some(true),
                }],
            );
        }

        let mut injected = Vec::new();
        let mut current_source: Option<SoftInterruptSource> = None;
        let mut current_author = None;
        let mut current_parts: Vec<String> = Vec::new();
        let mut current_images: Vec<(String, String)> = Vec::new();
        let mut current_ids: Vec<String> = Vec::new();

        let flush_group =
            |agent: &mut Self,
             injected: &mut Vec<InjectedSoftInterrupt>,
             source: SoftInterruptSource,
             parts: &mut Vec<String>,
             images: &mut Vec<(String, String)>,
             ids: &mut Vec<String>,
             author: &mut Option<jcode_session_types::MessageAuthor>,
             attachment_data: Option<jcode_session_types::MessageAttachments>| {
                if parts.is_empty() && images.is_empty() {
                    ids.clear();
                    *author = None;
                    return;
                }
                let content = parts.join("\n\n");
                parts.clear();
                let role = soft_interrupt_session_display_role(source);
                let mut content = content;
                let forwards_images = matches!(
                    source,
                    SoftInterruptSource::User | SoftInterruptSource::SwarmImages
                );
                let forwarded = if forwards_images && images.is_empty() {
                    match crate::session::image_catalog::compose(agent.session_id(), &content) {
                        Ok(blocks) => blocks,
                        Err(error) => {
                            content.push_str(&format!(
                                "\n\nImage attachment could not be loaded: {error:#}"
                            ));
                            None
                        }
                    }
                } else {
                    None
                };
                let image_origin = if forwarded.is_some() {
                    InputImageOrigin::Forwarded
                } else {
                    InputImageOrigin::Attached
                };
                let blocks = forwarded
                    .unwrap_or_else(|| soft_interrupt_blocks(&content, std::mem::take(images)));
                if matches!(
                    source,
                    SoftInterruptSource::User | SoftInterruptSource::JarvisUser
                ) {
                    agent.auto_poke_guard = Default::default();
                }
                agent.add_message_with_display_role(Role::User, blocks, role);
                let author = author.take();
                agent.session.set_last_message_author(author.clone());
                if !ids.is_empty() {
                    agent.session.rename_last_message(format!(
                        "queued:{}",
                        serde_json::Value::Array(
                            ids.iter().cloned().map(serde_json::Value::String).collect()
                        )
                    ));
                }
                if let Some(attachments) = attachment_data {
                    content = attachments.display_content.clone();
                    if !attachments.items.is_empty() {
                        agent.session.set_last_message_attachments(attachments);
                    }
                }
                let image_ids_event = agent.user_image_ids_event(
                    agent.session.message_count() - 1,
                    &content,
                    image_origin,
                );
                injected.push(InjectedSoftInterrupt {
                    content,
                    source,
                    author,
                    timestamp_ms: agent
                        .session
                        .last_message()
                        .and_then(|message| message.timestamp)
                        .map(|timestamp| timestamp.timestamp_millis()),
                    image_ids_event,
                    client_ids: std::mem::take(ids),
                });
            };

        for message in messages {
            let has_skill = message.active_skill.is_some();
            let has_markers = message.source == SoftInterruptSource::User
                && message.images.is_empty()
                && crate::session::image_catalog::contains_markers(&message.content);
            if let Some(skill) = message.active_skill.clone() {
                if let Some(source) = current_source.take() {
                    flush_group(
                        self,
                        &mut injected,
                        source,
                        &mut current_parts,
                        &mut current_images,
                        &mut current_ids,
                        &mut current_author,
                        None,
                    );
                }
                let previous_skill = self.active_skill.clone();
                if !self.set_queued_active_skill(Some(skill)) {
                    self.active_skill = previous_skill;
                    queue.push(message);
                    continue;
                }
            }
            if !message.attachments.is_empty() {
                if let Some(source) = current_source.take() {
                    flush_group(
                        self,
                        &mut injected,
                        source,
                        &mut current_parts,
                        &mut current_images,
                        &mut current_ids,
                        &mut current_author,
                        None,
                    );
                }
                let prepared = crate::session::session_path(self.session_id()).and_then(|path| {
                    crate::attachment::prepare(
                        &path.with_extension("attachments"),
                        message.attachments.clone(),
                    )
                });
                let prepared = match prepared {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        logging::warn(&format!("Failed to prepare queued attachment: {error:#}"));
                        queue.push(message);
                        continue;
                    }
                };
                let display_content = message.content.clone();
                current_author = message.author.clone();
                let mut content = message.content;
                prepared.apply_to(&mut content);
                current_parts.push(content);
                current_images.extend(message.images);
                current_images.extend(prepared.images);
                current_ids.extend(message.client_id);
                flush_group(
                    self,
                    &mut injected,
                    message.source,
                    &mut current_parts,
                    &mut current_images,
                    &mut current_ids,
                    &mut current_author,
                    Some(jcode_session_types::MessageAttachments {
                        display_content,
                        items: prepared.items,
                    }),
                );
                continue;
            }
            // User follow-ups may share a model message. Notifications must
            // retain their own delivery events and transcript entries.
            match current_source {
                Some(source)
                    if source != message.source
                        || current_author != message.author
                        || source != SoftInterruptSource::User
                        || !current_images.is_empty()
                        || ((has_markers || !message.images.is_empty())
                            && !current_parts.is_empty()) =>
                {
                    flush_group(
                        self,
                        &mut injected,
                        source,
                        &mut current_parts,
                        &mut current_images,
                        &mut current_ids,
                        &mut current_author,
                        None,
                    );
                    current_source = Some(message.source);
                }
                None => current_source = Some(message.source),
                _ => {}
            }
            current_author = message.author.clone();
            current_parts.push(message.content);
            current_images.extend(message.images);
            current_ids.extend(message.client_id);
            if has_skill || has_markers {
                flush_group(
                    self,
                    &mut injected,
                    message.source,
                    &mut current_parts,
                    &mut current_images,
                    &mut current_ids,
                    &mut current_author,
                    None,
                );
                current_source = None;
            }
        }

        if let Some(source) = current_source {
            flush_group(
                self,
                &mut injected,
                source,
                &mut current_parts,
                &mut current_images,
                &mut current_ids,
                &mut current_author,
                None,
            );
        }

        let save_error = if injected.is_empty() {
            None
        } else {
            self.session.save().err()
        };
        if injected.is_empty() || save_error.is_some() {
            self.session.truncate_messages(initial_message_count);
            self.active_skill = initial_active_skill;
            self.session.set_pinned_skill_names(initial_pinned_skills);
            self.refresh_profile_tool_policy();
            *queue = previous_queue;
            if let Some(err) = save_error {
                logging::warn(&format!(
                    "Failed to persist soft interrupt injection for {}: {}",
                    self.session_id(),
                    err
                ));
            }
            return Continue(Vec::new());
        }
        if !self.session.is_ephemeral()
            && let Err(err) = crate::soft_interrupt_store::overwrite(self.session_id(), &queue)
        {
            logging::warn(&format!(
                "Failed to persist delivered queue for {}: {}",
                self.session_id(),
                err
            ));
        }
        drop(queue);
        logging::info(&format!(
            "AGENT_SOFT_INTERRUPT_INJECT_COMMIT session={} groups={} total_content_bytes={}",
            self.session_id(),
            injected.len(),
            injected
                .iter()
                .map(|interrupt| interrupt.content.len())
                .sum::<usize>()
        ));
        Continue(injected)
    }

    /// Both delivery confirmation and persistence must agree on provenance.
    /// Only legacy events without a caller id need content-based recovery.
    pub(crate) fn relayed_display_role(
        content: &str,
        display_role: Option<&str>,
        client_ids: &[String],
    ) -> Option<StoredDisplayRole> {
        match display_role {
            Some("user") => None,
            Some("jarvis_user") => Some(StoredDisplayRole::JarvisUser),
            Some("file_activity") => Some(StoredDisplayRole::FileActivity),
            Some("background_task") => Some(StoredDisplayRole::BackgroundTask),
            // Unknown future notice types must not acknowledge user input.
            Some(_) => Some(StoredDisplayRole::System),
            None if client_ids.is_empty() => crate::message::legacy_display_role(content),
            None => None,
        }
    }

    /// Record a message a remote agent loop injected mid-turn, as if the
    /// local loop had injected it, and return the client notification.
    pub(super) fn record_relayed_soft_interrupt(
        &mut self,
        hosted: &crate::serverless_client::continuity::Tracking,
        content: String,
        display_role: Option<String>,
        client_ids: Vec<String>,
        images: Vec<(String, String)>,
    ) -> ServerEvent {
        logging::info(&format!(
            "AGENT_SOFT_INTERRUPT_RELAYED session={} content_bytes={} client_ids={}",
            self.session_id(),
            content.len(),
            client_ids.len()
        ));
        let role = Self::relayed_display_role(&content, display_role.as_deref(), &client_ids);
        if matches!(role, None | Some(StoredDisplayRole::JarvisUser)) {
            self.auto_poke_guard = Default::default();
        }
        self.add_message_with_display_role(
            Role::User,
            soft_interrupt_blocks(&content, images),
            role,
        );
        hosted.record_interleave(&self.session, display_role.as_deref());
        self.persist_session_best_effort("relayed soft interrupt");
        ServerEvent::SoftInterruptInjected {
            content,
            display_role: role.map(StoredDisplayRole::wire_name),
            point: "remote".to_string(),
            tools_skipped: None,
            client_ids,
            author: None,
            timestamp_ms: None,
        }
    }

    fn maybe_queue_todo_adoption_nudge(&self) {
        let mut already_nudged = false;
        let mut names = Vec::new();
        for message in self.session.iter_messages() {
            for block in &message.content {
                match block {
                    ContentBlock::ToolUse { name, .. } => names.push(name.as_str()),
                    ContentBlock::Text { text, .. }
                        if message.role == Role::User
                            && text.contains(crate::todo::TODO_ADOPTION_NUDGE_MESSAGE) =>
                    {
                        already_nudged = true;
                    }
                    _ => {}
                }
            }
        }
        if !crate::todo::todo_adoption_nudge_due(names.iter().copied(), false, already_nudged)
            || !crate::server::todo_reminders_enabled(self.session_id())
            || crate::todo::load_todos(self.session_id()).is_ok_and(|todos| !todos.is_empty())
        {
            return;
        }
        logging::info(&format!(
            "AGENT_TODO_ADOPTION_NUDGE session={} tool_calls={}",
            self.session_id(),
            names.len()
        ));
        self.queue_soft_interrupt(
            crate::todo::TODO_ADOPTION_NUDGE_MESSAGE.to_string(),
            Vec::new(),
            false,
            SoftInterruptSource::System,
        );
    }

    pub(super) fn maybe_queue_swarm_nudge(
        &self,
        swarm_nudge: &SwarmNudge,
        tools: &[ToolDefinition],
    ) {
        if self.session.parent_id().is_none()
            && !self.is_graceful_shutdown()
            && swarm_nudge.take_if_due(self.session_id(), tools)
        {
            self.queue_soft_interrupt(
                crate::todo::SWARM_PARALLELISM_NUDGE_MESSAGE.to_owned(),
                Vec::new(),
                false,
                SoftInterruptSource::System,
            );
        }
    }

    pub(super) fn take_post_tool_soft_interrupt(
        &mut self,
        swarm_nudge: &SwarmNudge,
        tools: &[ToolDefinition],
    ) -> PostToolInterruptOutcome {
        self.maybe_queue_todo_adoption_nudge();
        self.maybe_queue_swarm_nudge(swarm_nudge, tools);
        let injected = self.inject_soft_interrupts();
        if !injected.is_empty() {
            PostToolInterruptOutcome::SoftInterrupt {
                injected,
                point: "D",
            }
        } else {
            PostToolInterruptOutcome::NoInterrupt
        }
    }

    pub(super) fn build_soft_interrupt_events(
        injected: Vec<InjectedSoftInterrupt>,
        point: &'static str,
        tools_skipped: Option<usize>,
    ) -> Vec<ServerEvent> {
        logging::info(&format!(
            "AGENT_SOFT_INTERRUPT_EVENTS_BUILD groups={} point={} tools_skipped={:?} total_content_bytes={}",
            injected.len(),
            point,
            tools_skipped,
            injected
                .iter()
                .map(|interrupt| interrupt.content.len())
                .sum::<usize>()
        ));
        injected
            .into_iter()
            .enumerate()
            .flat_map(|(idx, interrupt)| {
                let delivery = ServerEvent::SoftInterruptInjected {
                    author: interrupt.author.clone(),
                    content: interrupt.content,
                    timestamp_ms: interrupt.timestamp_ms,
                    display_role: if interrupt.author.is_some() {
                        Some("system".into())
                    } else {
                        soft_interrupt_protocol_display_role(interrupt.source)
                    },
                    point: point.to_string(),
                    tools_skipped: if idx == 0 { tools_skipped } else { None },
                    client_ids: interrupt.client_ids,
                };
                std::iter::once(delivery).chain(interrupt.image_ids_event)
            })
            .collect()
    }
}

impl Agent {
    pub(super) fn user_image_ids_event(
        &self,
        index: usize,
        original: &str,
        origin: InputImageOrigin,
    ) -> Option<ServerEvent> {
        if let Some(message) = self.session.message_at(index) {
            let original = message
                .attachment_data
                .as_ref()
                .map_or(original, |attachments| attachments.display_content.as_str());
            let count = message
                .content
                .iter()
                .filter(|block| matches!(block, ContentBlock::Image { .. }))
                .count();
            if count > 0 {
                let (image_ids, image_ordinals): (Vec<_>, Vec<_>) = self
                    .session
                    .session_image_references_for_message(&message.id, 0..count)
                    .map(|(id, reference)| (id, reference.map_or(0, |image| image.ordinal)))
                    .unzip();
                if origin == InputImageOrigin::Forwarded
                    && let Some(content) =
                        crate::session::image_catalog::reanchor_markers(original, &image_ids)
                {
                    return Some(ServerEvent::UserImageIds {
                        original_content: original.to_owned(),
                        content,
                        image_ids,
                        image_ordinals,
                    });
                }
                let mut content = original.to_string();
                let mut missing = Vec::new();
                for (index, id) in image_ids.iter().enumerate() {
                    let hash = format!("[#image {}]", index + 1);
                    let plain = format!("[image {}]", index + 1);
                    let marker = format!("[#{id}]");
                    if content.contains(&hash) || content.contains(&plain) {
                        content = content.replace(&hash, &marker).replace(&plain, &marker);
                    } else {
                        missing.push(marker);
                    }
                }
                if !missing.is_empty() {
                    if !content.is_empty() {
                        content.push(' ');
                    }
                    content.push_str(&missing.join(" "));
                }
                return Some(ServerEvent::UserImageIds {
                    original_content: original.to_string(),
                    content,
                    image_ids,
                    image_ordinals,
                });
            }
        }
        None
    }
}

#[cfg(test)]
mod frozen_snapshot_memory_tests {
    use super::frozen_snapshot_memory_profile;
    use crate::agent::prompt_context::prompt_memory_metrics;
    use crate::agent::tool_lock::tool_memory_metrics;

    #[test]
    fn frozen_snapshot_memory_counts_schema_json_without_disclosing_schema() {
        let tools = [crate::message::ToolDefinition::new(
            "private-tool",
            "private-description",
            serde_json::json!({"type": "object", "properties": {"private-key": {"type": "string"}}}),
        )];
        let profile = frozen_snapshot_memory_profile(tool_memory_metrics(Some(&tools)), (0, 0, 0));
        assert_eq!(profile["locked_tools_count"], 1);
        assert_eq!(
            profile["locked_tools_json_bytes"],
            serde_json::to_vec(&tools).unwrap().len()
        );
        assert!(!profile.to_string().contains("private-"));
    }

    #[test]
    fn frozen_snapshot_memory_empty_and_absent_values() {
        let absent = frozen_snapshot_memory_profile(tool_memory_metrics(None), (0, 0, 0));
        assert_eq!(absent["locked_tools_count"], 0);
        assert_eq!(absent["locked_tools_json_bytes"], 0);
        assert_eq!(absent["agents_md_snapshot_capacity_bytes"], 0);
        assert_eq!(absent["prompt_skills_snapshot_count"], 0);
        assert_eq!(absent["prompt_skills_snapshot_capacity_bytes"], 0);
        let empty = frozen_snapshot_memory_profile(tool_memory_metrics(Some(&[])), (0, 0, 0));
        assert_eq!(empty["locked_tools_json_bytes"], 2);
    }

    #[test]
    fn frozen_snapshot_memory_counts_capacities_without_disclosing_content() {
        let mut agents_md = String::with_capacity(512);
        agents_md.push_str("private-project-instructions");
        let mut name = String::with_capacity(128);
        name.push_str("private-skill-name");
        let mut description = String::with_capacity(256);
        description.push_str("private-skill-description");
        let expected_capacity = name.capacity() + description.capacity();
        let skills = [crate::prompt::SkillInfo { name, description }];
        let profile = frozen_snapshot_memory_profile(
            (0, 0),
            prompt_memory_metrics(Some(&agents_md), &skills),
        );
        assert_eq!(
            profile["agents_md_snapshot_capacity_bytes"],
            agents_md.capacity()
        );
        assert_eq!(
            profile["prompt_skills_snapshot_capacity_bytes"],
            expected_capacity
        );
        assert_eq!(profile["prompt_skills_snapshot_count"], 1);
        assert!(!profile.to_string().contains("private-"));
    }
}
