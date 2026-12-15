use super::*;

impl JcodeClient {
    pub fn queue_prompt(
        &self,
        session_id: &str,
        prompt: jcode_harness_api::QueuedPrompt,
    ) -> Result<()> {
        self.queue_prompt_with_reminder(session_id, prompt, None)
    }

    /// Queue a prompt with a hidden instruction for the next standalone turn.
    pub fn queue_prompt_with_reminder(
        &self,
        session_id: &str,
        prompt: jcode_harness_api::QueuedPrompt,
        system_reminder: Option<&str>,
    ) -> Result<()> {
        self.queue_prompt_with_options(session_id, prompt, system_reminder, None)
    }

    /// Queue a prompt with a skill resolved and validated by the daemon.
    pub fn queue_prompt_with_skill(
        &self,
        session_id: &str,
        mut prompt: jcode_harness_api::QueuedPrompt,
        active_skill: Option<&str>,
    ) -> Result<()> {
        prompt.active_skill = active_skill.map(str::to_owned);
        self.queue_prompt_with_options(session_id, prompt, None, None)
    }

    /// Run a skill on a separate queued turn without changing session modes.
    pub fn queue_skill_invocation(
        &self,
        session_id: &str,
        mut prompt: jcode_harness_api::QueuedPrompt,
        name: &str,
        system_reminder: Option<&str>,
    ) -> Result<()> {
        prompt.active_skill = None;
        self.queue_prompt_with_options(session_id, prompt, system_reminder, Some(name))
    }

    fn queue_prompt_with_options(
        &self,
        session_id: &str,
        prompt: jcode_harness_api::QueuedPrompt,
        system_reminder: Option<&str>,
        run_skill: Option<&str>,
    ) -> Result<()> {
        self.request_ok(ApiRequest::QueuePrompt {
            session_id: session_id.into(),
            client_id: prompt.client_id,
            content: prompt.content,
            images: prompt.images,
            attachments: prompt.attachments,
            mode: prompt.mode,
            author: None,
            system_reminder: system_reminder.map(str::to_owned),
            active_skill: prompt.active_skill,
            run_skill: run_skill.map(str::to_owned),
        })
        .map(drop)
    }

    pub fn set_queued_prompt_mode(
        &self,
        session_id: &str,
        client_id: &str,
        mode: jcode_harness_api::QueuedPromptMode,
    ) -> Result<()> {
        self.request_ok(ApiRequest::SetQueuedPromptMode {
            session_id: session_id.into(),
            client_id: client_id.into(),
            mode,
        })
        .map(drop)
    }

    pub fn interrupt_queued_prompt(&self, session_id: &str, client_id: &str) -> Result<()> {
        self.request_ok(ApiRequest::InterruptQueuedPrompt {
            session_id: session_id.into(),
            client_id: client_id.into(),
        })
        .map(drop)
    }

    pub fn cancel_rollout(&self, session_id: &str, rollout_id: &str) -> Result<()> {
        self.request_ok(ApiRequest::CancelRollout {
            session_id: session_id.to_owned(),
            rollout_id: rollout_id.to_owned(),
        })
        .map(drop)
    }

    pub fn interrupt_queued_prompts(&self, session_id: &str, ids: Vec<String>) -> Result<()> {
        self.request_ok(ApiRequest::InterruptQueuedPrompts {
            session_id: session_id.into(),
            ids,
        })
        .map(drop)
    }

    pub fn get_queued_prompts(
        &self,
        session_id: &str,
    ) -> Result<Vec<jcode_harness_api::QueuedPrompt>> {
        match self
            .request_ok(ApiRequest::GetQueuedPrompts {
                session_id: session_id.into(),
            })?
            .event
        {
            ApiEvent::QueuedPrompts { prompts, .. } => Ok(prompts),
            other => Err(unexpected("queued_prompts", &other)),
        }
    }

    pub fn remove_queued_prompt(
        &self,
        session_id: &str,
        client_id: &str,
        prompt_id: &str,
    ) -> Result<jcode_harness_api::QueuedPromptRemovalOutcome> {
        match self
            .request_ok(ApiRequest::RemoveQueuedPrompt {
                session_id: session_id.into(),
                client_id: client_id.into(),
                prompt_id: prompt_id.into(),
            })?
            .event
        {
            ApiEvent::QueuedPromptRemoved { outcome, .. } => Ok(outcome),
            other => Err(unexpected("queued_prompt_removed", &other)),
        }
    }

    pub fn reorder_queued_prompts(
        &self,
        session_id: &str,
        client_id: &str,
        order: Vec<String>,
    ) -> Result<()> {
        self.request_ok(ApiRequest::ReorderQueuedPrompts {
            session_id: session_id.into(),
            client_id: client_id.into(),
            order,
        })
        .map(drop)
    }

    /// Hold a queued prompt open for editing (or release the hold) so the
    /// daemon cannot deliver it while the user edits it.
    pub fn set_queued_prompt_editing(
        &self,
        session_id: &str,
        client_id: &str,
        prompt_id: &str,
        editing: bool,
    ) -> Result<()> {
        self.request_ok(ApiRequest::SetQueuedPromptEditing {
            session_id: session_id.into(),
            client_id: client_id.into(),
            prompt_id: prompt_id.into(),
            editing,
        })
        .map(drop)
    }

    /// Replace a still-queued prompt in place, preserving its position, mode,
    /// and active skill.
    pub fn edit_queued_prompt(
        &self,
        session_id: &str,
        client_id: &str,
        prompt_id: &str,
        content: String,
        images: Vec<(String, String)>,
    ) -> Result<jcode_harness_api::QueuedPromptEditOutcome> {
        self.edit_queued_prompt_with_attachments(
            session_id,
            client_id,
            prompt_id,
            content,
            images,
            Vec::new(),
        )
    }

    pub fn edit_queued_prompt_with_attachments(
        &self,
        session_id: &str,
        client_id: &str,
        prompt_id: &str,
        content: String,
        images: Vec<(String, String)>,
        attachments: Vec<jcode_harness_api::Attachment>,
    ) -> Result<jcode_harness_api::QueuedPromptEditOutcome> {
        match self
            .request_ok(ApiRequest::EditQueuedPrompt {
                session_id: session_id.into(),
                client_id: client_id.into(),
                prompt_id: prompt_id.into(),
                content,
                images,
                attachments,
            })?
            .event
        {
            ApiEvent::QueuedPromptEdited { outcome, .. } => Ok(outcome),
            other => Err(unexpected("queued_prompt_edited", &other)),
        }
    }
}
