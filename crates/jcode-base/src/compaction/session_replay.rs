use super::{
    CompactionManager, CompactionProjection, CompactionReplay, CompactionReplayFormat, Message,
    Role, format_compaction_plan, replay,
};

impl CompactionManager {
    pub fn messages_for_api_session(
        &mut self,
        session: &mut crate::session::Session,
        supports_image_input: bool,
        format: CompactionReplayFormat,
    ) -> CompactionReplay {
        self.check_and_apply_compaction_with(session.provider_messages());
        self.messages_at_checked_checkpoint(session, supports_image_input, format)
    }

    /// Use only after polling the background task and authorizing a projection
    /// against that checkpoint. Leave later completions for the next request.
    pub fn messages_at_checked_checkpoint(
        &mut self,
        session: &mut crate::session::Session,
        supports_image_input: bool,
        format: CompactionReplayFormat,
    ) -> CompactionReplay {
        let accepts_native = format.accepts_native_summary();
        let (mut checkpoint_changed, warn_missing_native_summary) =
            self.prepare_checkpoint(session.provider_messages(), accepts_native);
        let (plan_changed, mut appended_plan_update) = self.refresh_plan(session);
        checkpoint_changed |= plan_changed;
        if let Some(message) = &mut appended_plan_update {
            self.append_plan_update(session, message);
        }
        let retained = replay::retained_checkpoint_messages(
            session.iter_messages_before(self.compacted_count),
        );
        let retained_len = retained.len();
        let mut projection = self.project_messages(
            session.provider_messages(),
            supports_image_input,
            accepts_native,
            retained,
        );
        self.project_native_context(session, None, format, &mut projection);
        self.project_session_plan(session, retained_len, format, &mut projection);
        CompactionReplay {
            messages: projection.messages,
            checkpoint_changed,
            appended_plan_update,
            warn_missing_native_summary,
        }
    }

    /// Use the caller's materialized suffix when it owns a separate history.
    pub fn messages_for_api_session_with(
        &mut self,
        session: &mut crate::session::Session,
        all_messages: &[Message],
        supports_image_input: bool,
        format: CompactionReplayFormat,
    ) -> CompactionReplay {
        self.check_and_apply_compaction_with(all_messages);
        let accepts_native = format.accepts_native_summary();
        let (mut checkpoint_changed, warn_missing_native_summary) =
            self.prepare_checkpoint(all_messages, accepts_native);
        let (plan_changed, mut appended_plan_update) = self.refresh_plan(session);
        checkpoint_changed |= plan_changed;
        let retained = if all_messages.len() == session.message_count() {
            replay::retained_checkpoint_messages(session.iter_messages_before(self.compacted_count))
        } else {
            Vec::new()
        };
        let retained_len = retained.len();
        let mut projection =
            self.project_messages(all_messages, supports_image_input, accepts_native, retained);
        self.project_native_context(session, Some(all_messages), format, &mut projection);
        if let Some(message) = &mut appended_plan_update {
            self.append_plan_update(session, message);
            projection.messages.push(message.clone());
        }
        self.project_session_plan(session, retained_len, format, &mut projection);
        CompactionReplay {
            messages: projection.messages,
            checkpoint_changed,
            appended_plan_update,
            warn_missing_native_summary,
        }
    }

    fn append_plan_update(&mut self, session: &mut crate::session::Session, message: &mut Message) {
        session.add_message_with_display_role(
            Role::User,
            message.content.clone(),
            Some(crate::session::StoredDisplayRole::System),
        );
        message.timestamp = session.last_message().and_then(|stored| stored.timestamp);
        self.notify_message_added_with(message);
    }

    /// Assemble the current checkpoint without advancing compaction, reading a
    /// pending plan, or rewriting session state.
    pub fn inspect_provider_messages(
        &self,
        session: &crate::session::Session,
        all_messages: &[Message],
        supports_image_input: bool,
        format: CompactionReplayFormat,
    ) -> CompactionProjection {
        let retained = replay::retained_checkpoint_messages(
            session.iter_messages_before(self.compacted_count),
        );
        let retained_len = retained.len();
        let mut projection = self.project_messages(
            all_messages,
            supports_image_input,
            format.accepts_native_summary(),
            retained,
        );
        self.project_native_context(session, Some(all_messages), format, &mut projection);
        self.project_session_plan(session, retained_len, format, &mut projection);
        projection
    }

    fn project_session_plan(
        &self,
        session: &crate::session::Session,
        retained_len: usize,
        format: CompactionReplayFormat,
        projection: &mut CompactionProjection,
    ) {
        let active = session.iter_messages_from(self.compacted_count);
        // Responses reuses past input by position. Anthropic also binds signed
        // thinking to all preceding input, even past a cache breakpoint, and
        // implicit prefix caches reuse only an exact earlier request.
        if !matches!(format, CompactionReplayFormat::PlainText) {
            replay::project_append_only_plan_updates(
                &mut projection.messages,
                self.plan_context.as_deref(),
                active,
            );
            return;
        }
        let checkpoint_index = (self.active_summary.is_some()
            && self
                .plan_context
                .as_ref()
                .is_some_and(|plan| !plan.is_empty()))
        .then_some(1 + retained_len);
        replay::project_current_plan(&mut projection.messages, checkpoint_index, active);
    }

    fn prepare_checkpoint(
        &mut self,
        all_messages: &[Message],
        accepts_native: bool,
    ) -> (bool, bool) {
        let discarded = self.discard_oversized_openai_native_compaction();
        let mut checkpoint_changed = self.recover_native_text(all_messages, accepts_native);
        checkpoint_changed |= discarded || self.decisions_updated || self.last_compaction.is_some();
        let warn_missing_native_summary = self.take_missing_native_summary_warning(accepts_native);
        (checkpoint_changed, warn_missing_native_summary)
    }

    fn refresh_plan(&mut self, session: &crate::session::Session) -> (bool, Option<Message>) {
        let mut checkpoint_changed = false;
        let mut current_plan = None;
        if self.active_summary.is_some() {
            let session_id = session.id();
            match format_compaction_plan(session_id) {
                Ok(plan) => {
                    let latest = session
                        .iter_messages_from(self.compacted_count)
                        .rev()
                        .find_map(replay::stored_plan_update);
                    if !plan.is_empty() || crate::todo::todos_exist(session_id).unwrap_or(false) {
                        current_plan = replay::current_plan_update(
                            &plan,
                            self.plan_context.as_deref().unwrap_or(&plan),
                            latest,
                        );
                    }
                    if self.plan_context.is_none() {
                        self.plan_context = Some(plan);
                        checkpoint_changed = true;
                    }
                }
                Err(error) if self.plan_context.is_none() => {
                    crate::logging::warn(&format!(
                        "[compaction] Could not load plan for {session_id}: {error}"
                    ));
                    self.plan_context = Some(String::new());
                    checkpoint_changed = true;
                }
                _ => {}
            }
        }
        (checkpoint_changed, current_plan)
    }
}
