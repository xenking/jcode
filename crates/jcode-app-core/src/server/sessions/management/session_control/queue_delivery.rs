use super::*;
use jcode_agent_runtime::QueuedMessageMode;

impl SessionControlHandle {
    /// Carry dispatch eligibility across a runtime handoff. Keep FIFO prompts
    /// separate and never request cancellation of the draining turn.
    pub(in crate::server) fn park_for_update(&self, fresh: Option<&str>) -> anyhow::Result<bool> {
        anyhow::ensure!(
            self.queue_available,
            "session queue unavailable while reconnecting"
        );
        // A peer can submit during another connection's active turn.
        // Keep its Steer prompts eligible for the next safe point.
        let active = crate::turn_cancel_registry::has_active_turn(&self.session_id);
        let mut queue = self
            .soft_interrupt_queue
            .lock()
            .map_err(|_| anyhow::anyhow!("queue lock poisoned"))?;
        let previous = queue.clone();
        // A direct message can arrive while a failed or unobserved turn
        // still has a backlog. Only a witnessed yield resumes that backlog.
        let parked = if let Some(id) = fresh
            && turn_stop_log::last_turn_yielded(&self.session_id) != Some(true)
        {
            queue
                .iter_mut()
                .find(|m| m.client_id.as_deref() == Some(id))
                .is_some_and(|m| Self::arm_for_update(std::slice::from_mut(m), active))
        } else {
            Self::arm_for_update(&mut queue, active)
        };
        if parked
            && let Err(error) = crate::soft_interrupt_store::overwrite(&self.session_id, &queue)
        {
            *queue = previous;
            return Err(error);
        }
        Ok(parked)
    }

    /// The original process can keep running if a later agent fails to
    /// checkpoint. Arm only the copy going to the replacement process.
    pub(crate) fn checkpoint_idle_queue(
        session: &str,
        pending: &[SoftInterruptMessage],
    ) -> anyhow::Result<()> {
        if turn_stop_log::last_turn_yielded(session) == Some(true) {
            return Self::checkpoint_after_yield(session, pending);
        }
        crate::soft_interrupt_store::overwrite(session, pending)
    }

    pub(in crate::server) fn checkpoint_after_yield(
        session: &str,
        pending: &[SoftInterruptMessage],
    ) -> anyhow::Result<()> {
        if !pending.is_empty() && !crate::turn_activity::stop_state(session)? {
            let mut next = pending.to_vec();
            Self::arm_for_update(&mut next, false);
            return crate::soft_interrupt_store::overwrite(session, &next);
        }
        crate::soft_interrupt_store::overwrite(session, pending)
    }

    fn arm_for_update(queue: &mut [SoftInterruptMessage], active: bool) -> bool {
        let mut parked = false;
        for message in queue.iter_mut().filter(|m| {
            m.source == SoftInterruptSource::User && m.client_id.is_some() && !m.mode.is_in_flight()
        }) {
            // Holds are connection-local. Persist the FIFO positions behind a
            // hold too, so a replacement daemon can resume the full queue.
            if message.mode == QueuedMessageMode::Steer {
                if active {
                    continue;
                }
                message.mode = QueuedMessageMode::AfterYield;
            }
            message.urgent = true;
            parked = true;
        }
        parked
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Keep queue insertion aligned with the request payload"
    )]
    pub(in crate::server) fn enqueue_user_prompt_with_skill(
        &self,
        client_id: String,
        content: String,
        images: Vec<(String, String)>,
        mode: QueuedMessageMode,
        system_reminder: Option<String>,
        active_skill: Option<String>,
        attachments: Vec<jcode_session_types::Attachment>,
        author: Option<jcode_session_types::MessageAuthor>,
        resume_stopped: bool,
    ) -> anyhow::Result<bool> {
        anyhow::ensure!(
            self.queue_available,
            "session queue unavailable while reconnecting"
        );
        anyhow::ensure!(!client_id.trim().is_empty(), "client_id must not be empty");
        let has_input = !content.trim().is_empty() || !images.is_empty() || !attachments.is_empty();
        let (delivery, after_stop) = crate::turn_activity::global()
            .admit_queue_write(&self.session_id, resume_stopped && has_input)?;
        if !has_input
            && let Some(reminder) = system_reminder.as_deref()
            && super::super::reload_recovery::is_delivered_continuation(&self.session_id, reminder)?
        {
            return Ok(true);
        }

        let mut queue = self
            .soft_interrupt_queue
            .lock()
            .map_err(|_| anyhow::anyhow!("queue lock poisoned"))?;
        let index = queue
            .iter()
            .position(|message| message.client_id.as_deref() == Some(&client_id));
        if let Some(index) = index {
            let existing = &queue[index];
            anyhow::ensure!(
                existing.content == content
                    && existing.images == images
                    && existing.attachments == attachments
                    && existing.active_skill == active_skill
                    && existing.system_reminder == system_reminder
                    && existing.author == author
                    && (existing.mode == mode
                        || existing.mode.is_in_flight()
                        || existing.starts_after_stop()),
                "client_id already belongs to another prompt"
            );
        } else if self.user_prompt_was_delivered(&client_id)? {
            return Ok(true);
        }
        if has_input {
            super::super::reload_recovery::supersede(&self.session_id)?;
        }

        // Parked requests may follow unarmed backlog. Preserve their relative
        // order when inserting a new submission or resuming a stopped one.
        let after_eligible = |items: &[SoftInterruptMessage]| {
            items
                .iter()
                .rposition(|m| m.mode.is_in_flight() || m.starts_after_stop())
                .map_or(0, |last| last + 1)
        };
        if let Some(index) = index {
            let existing = &queue[index];
            if after_stop
                && existing.source == SoftInterruptSource::User
                && !existing.mode.is_in_flight()
                && !existing.starts_after_stop()
            {
                let previous = queue.clone();
                let mut prompt = queue.remove(index);
                prompt.mode = QueuedMessageMode::AfterYield;
                prompt.urgent = true;
                let slot = after_eligible(&queue);
                queue.insert(slot, prompt);
                if let Err(error) = crate::soft_interrupt_store::overwrite(&self.session_id, &queue)
                {
                    *queue = previous;
                    return Err(error);
                }
            }
        } else {
            // An idle mobile send also arrives as QueuePrompt. A failure holds
            // the previous backlog, not this new explicit request. A retry
            // with a known client ID must never promote an older prompt.
            let start_now = after_stop
                || (resume_stopped
                    && has_input
                    && !crate::turn_cancel_registry::has_active_turn(&self.session_id)
                    && turn_stop_log::last_turn_yielded(&self.session_id) != Some(true));
            let index = if start_now {
                after_eligible(&queue)
            } else {
                queue.len()
            };
            queue.insert(
                index,
                SoftInterruptMessage {
                    attachments,
                    active_skill,
                    system_reminder,
                    content,
                    images,
                    urgent: start_now || mode == QueuedMessageMode::Steer,
                    source: SoftInterruptSource::User,
                    author,
                    mode: if start_now && (after_stop || mode != QueuedMessageMode::Queue) {
                        QueuedMessageMode::AfterYield
                    } else {
                        mode
                    },
                    client_id: Some(client_id),
                    editing_by: None,
                },
            );
            if let Err(error) = crate::soft_interrupt_store::overwrite(&self.session_id, &queue) {
                queue.remove(index);
                return Err(error);
            }
        }
        drop(queue);

        if has_input && (!after_stop || delivery.commit_queue_resume(&self.session_id)) {
            crate::server::runtime_ssh_loops::set_user_stopped(&self.session_id, false);
        }
        if index.is_none() && !after_stop && mode == QueuedMessageMode::Steer {
            self.wake_blocking_waits(true, SoftInterruptSource::User);
        }
        Ok(false)
    }
}
