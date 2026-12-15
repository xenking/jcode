use super::*;
use crate::logging;
use crate::message::{Message, ToolDefinition};
use crate::prompt::SplitSystemPrompt;

impl Agent {
    pub(super) fn memory_injected_event(memory: &crate::memory::PendingMemory) -> ServerEvent {
        let count = memory.count.max(1);
        let computed_age_ms = memory.computed_at.elapsed().as_millis() as u64;
        crate::memory::record_injected_prompt(&memory.prompt, count, computed_age_ms);
        ServerEvent::MemoryInjected {
            count,
            prompt: memory.prompt.clone(),
            display_prompt: memory.display_prompt.clone(),
            prompt_chars: memory.prompt.chars().count(),
            computed_age_ms,
            memory: jcode_session_types::MemoryDisplay::auto_recalled(&memory.display_items),
        }
    }

    pub(super) fn record_memory_injection_in_session(
        &mut self,
        memory: &crate::memory::PendingMemory,
    ) {
        let count = memory.count.max(1);
        let age_ms = memory.computed_at.elapsed().as_millis() as u64;
        let summary = if count == 1 {
            "🧠 auto-recalled 1 memory".to_string()
        } else {
            format!("🧠 auto-recalled {} memories", count)
        };
        let display_prompt = memory.display_prompt.clone().unwrap_or_else(|| {
            if memory.prompt.trim().is_empty() {
                "# Memory\n\n## Notes\n1. (empty injection payload)".to_string()
            } else {
                memory.prompt.clone()
            }
        });

        self.session.record_memory_injection(
            summary,
            display_prompt,
            count as u32,
            age_ms,
            memory.memory_ids.clone(),
            memory.display_items.clone(),
        );
    }

    /// Adopt the exact bytes this session sent, and its AGENTS.md and skill
    /// inputs. Legacy snapshots have only the latter and upgrade on next send.
    /// An explicit move to another directory keeps the existing recapture rule.
    pub(super) fn adopt_recorded_prompt_inputs(&mut self) -> bool {
        if crate::tool::remote_exec::reserved_worker_scope(self.session.id()) {
            return false;
        }
        let Some(recorded) = crate::session::load_prompt_inputs(self.session.id()) else {
            return false;
        };
        if recorded.working_dir != self.session.working_dir().map(str::to_owned) {
            return false;
        }
        self.prompt.adopt(
            recorded,
            self.session.working_dir().map(std::path::Path::new),
        );
        true
    }

    /// Record the inputs of the system prompt about to be sent, once per
    /// capture, so [`Self::adopt_recorded_prompt_inputs`] can restore them.
    pub(super) fn record_prompt_inputs(&mut self) -> anyhow::Result<()> {
        if self.session.is_ephemeral() || crate::tool::remote_exec::reserved_worker_scope(self.session.id()) {
            return Ok(());
        }
        let Some(inputs) = self
            .prompt
            .unrecorded_inputs(self.session.working_dir().map(str::to_owned))
        else {
            return Ok(());
        };
        crate::session::save_prompt_inputs(self.session.id(), &inputs)?;
        self.prompt.mark_recorded();
        Ok(())
    }

    pub(crate) fn runtime_skills_snapshot(&self) -> serde_json::Value {
        let registry = self.current_skills_snapshot();
        let skills: Vec<_> = registry
            .list()
            .into_iter()
            .map(crate::skill::Skill::listing_entry)
            .collect();
        let endorsed: Vec<_> = crate::skill::endorsed_skills().iter().map(|skill| serde_json::json!({
            "name": skill.name, "description": skill.description, "category": skill.category,
            "source": skill.source, "install": skill.install, "installed": registry.contains(skill.name),
        })).collect();
        serde_json::json!({"skills": skills, "endorsed": endorsed, "active_skill": self.active_skill, "pinned_skills": self.session.pinned_skill_names(),
            "skill_advice": super::skill_advice::snapshot(self.session.id())})
    }

    pub(crate) fn runtime_agent_model_overrides(&self) -> serde_json::Value {
        serde_json::json!(self.session.agent_model_overrides())
    }

    pub(crate) async fn runtime_context_snapshot(&self) -> serde_json::Value {
        let mut context = self.debug_context().await;
        context["messages"] = serde_json::json!(self.session.visible_conversation_messages());
        context["context_window"] = serde_json::json!(self.provider_context_window());
        context
    }

    /// Explicitly prepare/freeze the same tool surface used by provider turns.
    /// Unlike `debug_context`, this may update the tool cache. It never calls a provider.
    pub async fn prepare_debug_context(&mut self) -> serde_json::Value {
        let prepared_tools = self.tool_definitions().await;
        let mut context = self.debug_context().await;
        context["prepared_tools"] = serde_json::json!(prepared_tools);
        context
    }

    /// Inspect the next request's static context without inference, prewarming,
    /// or locking a new tool snapshot. Pending memory is deliberately not consumed.
    pub async fn debug_context(&self) -> serde_json::Value {
        let prompt = self.build_system_prompt_split(None);
        let current_tools = self.tool_definitions_for_debug().await;
        let locked = self.tool_lock.request_snapshot();
        let effective_tools = locked.as_deref().unwrap_or(&current_tools);
        let locked_tool_names = locked.as_deref().map(|tools| {
            tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>()
        });
        serde_json::json!({
            "session_id": self.session.id(),
            "working_dir": self.session.working_dir(),
            "mode": if self.is_desktop_selfdev() { "desktop" }
                else if self.session.is_canary() { "cli" } else { "regular" },
            "is_canary": self.session.is_canary(),
            "system_prompt": {
                "static": prompt.static_part,
                "dynamic": prompt.dynamic_part,
                "pending_memory_included": false,
            },
            "tools_locked": self.tool_lock.is_locked(),
            "locked_tool_names": locked_tool_names,
            "effective_tools": effective_tools,
            "current_tools": current_tools,
        })
    }

    pub(super) fn log_prompt_prefix_accounting(
        &self,
        split: &crate::prompt::SplitSystemPrompt,
        tools: &[ToolDefinition],
    ) {
        logging::debug_lazy(|| {
            let family = jcode_message_types::TokenFamily::from_model(&self.provider_model());
            let system_tokens = split.estimated_tokens(family);
            let tool_tokens = ToolDefinition::aggregate_prompt_token_estimate(tools, family);
            let prefix_tokens = system_tokens + tool_tokens;
            format!(
                "Prompt prefix estimate: total={prefix_tokens} tokens (system={system_tokens} tools={tool_tokens})"
            )
        });
    }

    pub(super) fn build_memory_prompt_nonblocking_shared(
        &self,
        messages: std::sync::Arc<[Message]>,
        _memory_event_tx: Option<crate::memory::MemoryEventSink>,
    ) -> Option<crate::memory::PendingMemory> {
        if !self.memory_enabled {
            return None;
        }

        let session_id = self.session.id();

        // Typed notifications (worker reports, background completions,
        // reminders) wake the model without a human turn. They neither consume
        // pending recall nor start a lookup: a request-only recall item would
        // vanish on the next request and force a full Responses replay.
        let fresh_user_turn = crate::message::ends_with_fresh_user_turn(&messages)
            && !self.session.ends_with_notification_only_turn();
        let pending = if fresh_user_turn {
            crate::memory::take_pending_memory_for_project(session_id, self.session.working_dir())
        } else {
            None
        };

        // Use the persistent memory-agent pipeline as the single source of truth.
        // Running both this and the legacy MemoryManager background retrieval path
        // can prepare overlapping pending prompts for the same turn, which makes
        // memory injection feel overly aggressive.
        // Relevance results are consumed only at the start of a fresh user turn.
        // Enqueuing again after every tool result runs the local embedding model
        // for each provider continuation without creating an additional injection
        // opportunity. One update per user turn keeps memory current while avoiding
        // redundant 512-token inference during tool-heavy agent loops.
        if fresh_user_turn {
            crate::memory_agent::update_context_sync_with_dir(
                session_id,
                messages,
                self.session.working_dir().map(str::to_owned),
            );
        }

        pending
    }

    /// Build split system prompt for better caching
    /// Keep live screen context separate so provider adapters can attach it
    /// without changing the stable instructions. Anthropic sends it at the tail.
    pub(super) fn build_system_prompt_split(
        &self,
        memory_prompt: Option<&str>,
    ) -> SplitSystemPrompt {
        self.system_prompt_with_accounting(memory_prompt, false).0
    }

    pub(super) fn system_prompt_with_accounting(
        &self,
        memory_prompt: Option<&str>,
        account_skills: bool,
    ) -> (SplitSystemPrompt, Option<usize>) {
        let (static_part, custom_prompt, skills_chars) = self
            .prompt
            .frozen_prompt(account_skills)
            .unwrap_or_else(|| {
                let sources = self
                    .prompt
                    .bootstrap_sources()
                    .expect("unfrozen prompt has bootstrap sources");
                let (text, skills_chars) = self.render_static_prompt(sources, &self.model_prompt());
                (
                    text,
                    self.session.system_prompt().is_some(),
                    Some(skills_chars),
                )
            });
        let mut dynamic_part = match (custom_prompt, memory_prompt) {
            (false, Some(memory)) => memory.to_owned(),
            _ => String::new(),
        };
        dynamic_part.push_str(&crate::screen_context::dynamic_prompt(self.session_id()));
        (
            SplitSystemPrompt {
                static_part,
                dynamic_part,
            },
            skills_chars,
        )
    }

    fn render_static_prompt(
        &self,
        sources: &crate::prompt::StaticPromptSources,
        model_prompt: &crate::model_prompt::ModelPrompt,
    ) -> (String, usize) {
        if let Some(override_prompt) = self.session.system_prompt() {
            return (
                self.append_session_system_prompt(override_prompt.to_string()),
                0,
            );
        }
        let working_dir = self.session.working_dir().map(std::path::Path::new);
        let session_id = self.session_id().to_string();
        // A line about a tool stays only when the session may call it and the
        // tool exists here (opt-in tools such as codemode or advisor).
        let registry = &self.registry;
        let tool_gate = move |name: &str| {
            crate::tool::session_allows_tool(&session_id, name)
                && registry.try_has_tool(name).unwrap_or(true)
        };
        let profile = self.profile_prompt();
        let composition = crate::prompt::PromptComposition {
            tool_gate: Some(&tool_gate),
            profile: profile.as_ref(),
            model_prompt: Some(model_prompt),
        };
        let (text, skills_chars) =
            self.prompt
                .render(sources, self.session.is_canary(), working_dir, &composition);
        (self.append_session_system_prompt(text), skills_chars)
    }

    /// Family guidance and user model prompt rules for the current model.
    pub(super) fn model_prompt(&self) -> crate::model_prompt::ModelPrompt {
        crate::model_prompt::resolve(
            &crate::config::config().agents,
            self.provider.name(),
            &self.provider.model(),
        )
    }

    /// Finalize at the first real request, after the SDK has had a chance to
    /// supply creation options. Debug inspection and speculative warmup do not
    /// commit the prefix.
    pub(super) fn freeze_static_prompt(&mut self) {
        self.rerender_after_model_prompt_change();
        if let Some(sources) = self.prompt.bootstrap_sources() {
            let model_prompt = self.model_prompt();
            let (text, skills_chars) = self.render_static_prompt(sources, &model_prompt);
            let snapshot = crate::prompt::StaticPromptSnapshot {
                text,
                file_versions: self
                    .session
                    .system_prompt()
                    .is_none()
                    .then(|| sources.files.versions()),
                skills_chars: Some(skills_chars),
                model_prompt_key: model_prompt.key,
                rendered_for_model: self.provider.model(),
            };
            self.prompt.freeze(snapshot);
        }
    }

    /// A model switch already starts a new provider cache, so when it changes
    /// which model prompt rules match, the prefix is rendered again for the
    /// new model. A switch within the same rules keeps the frozen bytes, and
    /// a config edit alone never changes a running session.
    fn rerender_after_model_prompt_change(&mut self) {
        let Some(snapshot) = self.prompt.frozen() else {
            return;
        };
        if self.session.system_prompt().is_some()
            || snapshot.rendered_for_model.is_empty()
            || snapshot.rendered_for_model == self.provider.model()
            || snapshot.model_prompt_key == self.model_prompt().key
        {
            return;
        }
        self.prompt
            .rebootstrap(self.session.working_dir().map(std::path::Path::new));
    }

    pub(super) fn announce_prompt_file_changes(&mut self) -> anyhow::Result<()> {
        let Some(snapshot) = self.prompt.frozen() else {
            return Ok(());
        };
        let Some(previous) = snapshot.file_versions.as_ref() else {
            return Ok(());
        };
        let working_dir = self.session.working_dir().map(std::path::Path::new);
        let files = crate::prompt::PromptFiles::load(working_dir);
        let Some((reminder, versions)) = files.change_reminder(previous) else {
            return Ok(());
        };
        self.add_message_with_display_role(
            crate::message::Role::User,
            vec![crate::message::ContentBlock::Text {
                text: reminder,
                cache_control: None,
            }],
            Some(crate::session::StoredDisplayRole::System),
        );
        // Persist the model-visible message before committing its baseline.
        self.session.save()?;
        self.prompt.set_file_versions(versions);
        self.record_prompt_inputs()
    }

    fn append_session_system_prompt(&self, mut prompt: String) -> String {
        let (append, jarvis) = if let Some(mode) = self.hosted_jarvis {
            (Some(crate::jarvis_voice::prompt(mode)), true)
        } else if let Some(config) = crate::tool::sdk::config(self.session_id()) {
            let jarvis = self.is_jarvis_root(&config);
            (config.system_prompt_append, jarvis)
        } else {
            return prompt;
        };
        if let Some(append) = append {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str(&append);
            if jarvis {
                prompt.push_str("\n\n");
                prompt.push_str(include_str!("jarvis_coordinator.md").trim());
            }
        }
        if self.session.worker_isolation() == jcode_session_types::WorkerIsolation::ReadOnly {
            prompt.push_str("\n\nRead-only worker: do not run state-changing commands in the checkout. Do not create, change, move, or delete checkout files or create commits. Write notes and reports to scratch or temp.");
        }
        prompt
    }

    /// Non-blocking memory prompt - takes pending result and spawns check for next turn
    #[cfg(test)]
    pub(super) fn build_memory_prompt_nonblocking(
        &self,
        messages: &[Message],
        _memory_event_tx: Option<crate::memory::MemoryEventSink>,
    ) -> Option<crate::memory::PendingMemory> {
        self.build_memory_prompt_nonblocking_shared(messages.to_vec().into(), _memory_event_tx)
    }
}

// Pinned skills and modes: which are active for a session, how a client's
// selection is reconciled with it, and how a change is announced to the model.
impl Agent {
    /// Synchronize the remote client's selected skill, accepting only names
    /// present in the daemon's own registry snapshot.
    pub(crate) fn set_remote_active_skill(&mut self, active_skill: Option<String>) -> bool {
        match active_skill {
            // Clients report only the primary pinned skill. When the session
            // already pins it, together with other modes, keep the whole set.
            Some(name) if self.session.pinned_skill_names().contains(&name) => true,
            Some(name) => self.set_pinned_skill(Some(&name)).is_ok(),
            None => true,
        }
    }

    pub(crate) fn set_pinned_skill(&mut self, name: Option<&str>) -> Result<()> {
        self.set_pinned_skills(name.map(str::to_owned).into_iter().collect())
    }

    pub(crate) fn invoke_pinned_skill(&mut self, name: &str, arguments: &str) -> Result<()> {
        if self.current_skills_snapshot().get(name).is_none() {
            anyhow::bail!(crate::skill::unknown_skill_message(name));
        }
        let previous = self.active_skill_announcement();
        self.begin_setting_change();
        self.session.set_pinned_skill_invocation(name, arguments);
        self.active_skill = Some(name.to_owned());
        if self.active_skill_announcement() != previous {
            self.announce_active_skill_inner();
        }
        self.log_setting_changes("a skill invocation pinned it");
        self.session.save()?;
        self.sync_skill_advice_pins();
        let surface = crate::local_usage::Surface::current();
        if surface != crate::local_usage::Surface::Tui {
            crate::local_usage::record(crate::local_usage::Kind::SlashCommand, name, surface);
        }
        crate::local_usage::record(crate::local_usage::Kind::SkillActivation, name, surface);
        Ok(())
    }

    /// The `skill_suggestion accept <id>` runtime command. A mode joins the
    /// pinned set after the modes already pinned. Any other skill leaves the
    /// pinned set alone and applies to the current task only, through a
    /// one-off reminder on the turn the connection starts from
    /// `NEXT_PROMPT` and `NEXT_SYSTEM_REMINDER`. An unknown or stale id
    /// changes nothing and starts no turn.
    pub(crate) fn accept_skill_suggestion(
        &mut self,
        id: &str,
    ) -> Result<(serde_json::Value, String)> {
        let session_id = self.session.id().to_owned();
        let Some(name) = crate::skill::advice::accept(&session_id, id)? else {
            let mut data = serde_json::to_value(super::skill_advice::snapshot(&session_id))?;
            data["changed"] = serde_json::json!(false);
            return Ok((data, "That suggestion is no longer pending.".to_owned()));
        };
        let registry = self.current_skills_snapshot();
        let skill = registry
            .get(&name)
            .ok_or_else(|| anyhow::anyhow!(crate::skill::unknown_skill_message(&name)))?;
        let pinned = self.session.pinned_skill_names().to_vec();
        let is_mode = skill.is_mode();
        let (prompt, reminder, message) = if is_mode {
            if !pinned.contains(&name) {
                let mut next = pinned;
                next.push(name.clone());
                self.set_pinned_skills(next)?;
            }
            (
                format!("Use the /{name} mode for the current task."),
                None,
                format!("Pinned /{name} alongside the active modes."),
            )
        } else {
            crate::local_usage::record(
                crate::local_usage::Kind::SkillActivation,
                &skill.name,
                crate::local_usage::Surface::current(),
            );
            let modes = if pinned.is_empty() {
                String::new()
            } else {
                format!(
                    " The active session modes ({}) stay in force.",
                    pinned.join(", ")
                )
            };
            let base_dir = skill
                .path
                .parent()
                .map_or_else(|| ".".to_owned(), |dir| dir.display().to_string());
            let instructions =
                skill.render_prompt("", self.session.working_dir().map(std::path::Path::new));
            (
                format!("Use /{name} for the current task."),
                Some(format!(
                    "# Skill for the current task\n\nThe user accepted the suggested skill /{name}. Apply it to the current task only; it is not a session mode.{modes}\n\n## Skill: {name}\n\n**Base directory**: {base_dir}\n\n{}",
                    instructions.trim()
                )),
                format!("Running /{name} for the current task."),
            )
        };
        let mut data = serde_json::to_value(super::skill_advice::snapshot(&session_id))?;
        data["changed"] = serde_json::json!(true);
        data["accepted"] = serde_json::json!({"skill": name, "is_mode": is_mode});
        data["pinned_skills"] = serde_json::json!(self.session.pinned_skill_names());
        data[super::skill_advice::NEXT_PROMPT] = serde_json::json!(prompt);
        if let Some(reminder) = reminder {
            data[super::skill_advice::NEXT_SYSTEM_REMINDER] = serde_json::json!(reminder);
        }
        Ok((data, message))
    }

    pub(super) fn set_pinned_skills(&mut self, next: Vec<String>) -> Result<()> {
        let skills = self.current_skills_snapshot();
        if let Some(missing) = next.iter().find(|name| skills.get(name).is_none()) {
            anyhow::bail!(crate::skill::unknown_skill_message(missing));
        }
        if self.session.pinned_skill_names() == next && self.active_skill.as_ref() == next.first() {
            return Ok(());
        }
        for name in next
            .iter()
            .filter(|name| !self.session.pinned_skill_names().contains(name))
        {
            crate::local_usage::record(
                crate::local_usage::Kind::SkillActivation,
                name,
                crate::local_usage::Surface::current(),
            );
        }
        self.begin_setting_change();
        self.session.set_pinned_skill_names(next);
        self.active_skill = self.session.pinned_skill().map(str::to_owned);
        if self.active_skill.is_some() {
            self.announce_active_skill();
        } else {
            self.add_message_with_display_role(
                Role::User,
                vec![ContentBlock::Text {
                    text: format!(
                        "<system-reminder>\n{}\n</system-reminder>",
                        crate::skill::MODE_OFF_REMINDER
                    ),
                    cache_control: None,
                }],
                Some(StoredDisplayRole::System),
            );
        }
        self.log_setting_changes(SettingCause::User);
        self.session.save()?;
        self.sync_skill_advice_pins();
        Ok(())
    }

    pub(crate) fn inherit_pinned_skill(&mut self, parent: &Session) -> Result<()> {
        self.session.inherit_pinned_skill(parent);
        self.restore_pinned_skill();
        self.session.save()?;
        Ok(())
    }

    pub(crate) fn mode_command(&mut self, argument: &str) -> Result<String> {
        let surface = crate::local_usage::Surface::current();
        if surface != crate::local_usage::Surface::Tui {
            crate::local_usage::record(crate::local_usage::Kind::SlashCommand, "mode", surface);
        }
        match argument.trim() {
            "" => {}
            "off" => self.set_pinned_skill(None)?,
            toggle if toggle.starts_with("toggle ") => {
                let name = toggle.trim_start_matches("toggle ");
                let mut names = self.session.pinned_skill_names().to_vec();
                if let Some(index) = names.iter().position(|active| active == name) {
                    names.remove(index);
                } else {
                    names.push(name.to_owned());
                }
                self.set_pinned_skills(names)?;
            }
            name => self.set_pinned_skill(Some(name))?,
        }
        Ok(format!(
            "Session mode: {}",
            if self.session.pinned_skill_names().is_empty() {
                "off".into()
            } else {
                self.session.pinned_skill_names().join(", ")
            }
        ))
    }

    pub(super) fn restore_pinned_skill(&mut self) {
        self.active_skill = self.session.pinned_skill().map(str::to_owned);
        self.sync_skill_advice_pins();
        let Some(announcement) = self.active_skill_announcement() else {
            return;
        };
        let start = self
            .session
            .compaction()
            .as_ref()
            .map_or(0, |state| state.compacted_count);
        if self.session.latest_mode_notice(start) != Some(announcement.as_str()) {
            self.announce_active_skill();
        }
    }

    pub(super) fn set_queued_active_skill(&mut self, active_skill: Option<String>) -> bool {
        let Some(name) = active_skill else {
            return true;
        };
        if self.current_skills_snapshot().get(&name).is_none() {
            return false;
        }
        if !self.session.pinned_skill_names().contains(&name) {
            crate::local_usage::record(
                crate::local_usage::Kind::SkillActivation,
                &name,
                crate::local_usage::Surface::current(),
            );
            self.session.set_pinned_skill_names(vec![name]);
        }
        self.restore_pinned_skill();
        true
    }

    pub(super) fn shape_pinned_modes(session: &Session, messages: &mut Vec<Message>) {
        let start = session
            .compaction()
            .as_ref()
            .map_or(0, |state| state.compacted_count);
        let legacy_end = session.legacy_mode_prefix_len();
        let notices: std::collections::HashMap<_, _> = session
            .iter_messages_from(start)
            .enumerate()
            .filter_map(|(offset, stored)| {
                let key = (stored.timestamp, Session::mode_notice(stored)?);
                Some((key, start + offset < legacy_end))
            })
            .collect();
        if notices.len() < 2 {
            return;
        }

        let mut previous = None;
        let mut remove = std::collections::HashSet::new();
        for (index, message) in messages.iter().enumerate() {
            let (Role::User, [ContentBlock::Text { text, .. }]) =
                (&message.role, message.content.as_ref())
            else {
                continue;
            };
            let Some(&legacy) = notices.get(&(message.timestamp, text.as_str())) else {
                continue;
            };
            if let Some((last_index, last_text)) = previous {
                if last_text == text.as_str() {
                    remove.insert(index);
                    continue;
                }
                // Never remove a sent notice on a new transition. The new
                // notice explicitly supersedes the previous instructions.
                if legacy {
                    remove.insert(last_index);
                }
            }
            previous = Some((index, text.as_str()));
        }
        let mut index = 0;
        messages.retain(|_| {
            let retain = !remove.contains(&index);
            index += 1;
            retain
        });
    }

    pub(super) fn active_skill_announcement(&self) -> Option<String> {
        self.active_skill.as_ref()?;
        let skills = self.current_skills_snapshot();
        Session::render_pinned_skill_announcement(self.session.pinned_skill_names(), |name| {
            skills.get(name).map(|skill| {
                skill.render_prompt(
                    self.session.pinned_skill_arguments(name),
                    self.session.working_dir().map(std::path::Path::new),
                )
            })
        })
        .or_else(|| {
            self.session
                .stored_pinned_skill_announcement()
                .map(str::to_owned)
        })
    }

    /// Record the newly active skill's instructions as a hidden transcript
    /// message. The system prompt stays byte-identical across skill changes.
    pub(crate) fn announce_active_skill(&mut self) {
        if self.announce_active_skill_inner() {
            self.persist_session_best_effort("active skill announcement");
        }
    }

    pub(super) fn announce_active_skill_inner(&mut self) -> bool {
        let Some(text) = self.active_skill_announcement() else {
            return false;
        };
        let label = Session::mode_feed_label(&text);
        let previous = self
            .session
            .latest_mode_notice(0)
            .and_then(Session::mode_feed_label);
        self.add_message_with_display_role(
            Role::User,
            vec![ContentBlock::Text {
                text,
                cache_control: None,
            }],
            Some(StoredDisplayRole::System),
        );
        if let Some(message) = label.filter(|label| previous.as_ref() != Some(label)) {
            crate::bus::Bus::global().publish(crate::bus::BusEvent::SettingChange {
                session_id: self.session.id().to_owned(),
                message,
            });
        }
        true
    }
}
