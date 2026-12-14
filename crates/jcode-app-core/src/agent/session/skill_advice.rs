//! Skill advice glue: mirror pinned modes into the advice store, build the
//! judge digest, and run the background judge after a user-driven turn.
//!
//! The judge runs on its own task after the turn has finished. It holds the
//! agent lock only to copy a digest, never during the sidecar call, and its
//! result goes to the advice store, never into the session transcript.

use super::*;
use crate::skill::advice::{self, JudgeRequest, TodoView, TurnDigest};

/// Completed turns the judge reads.
const DIGEST_TURNS: usize = 4;

/// Completion backend for the judge. The sidecar in production; tests stub it.
#[async_trait::async_trait]
pub(crate) trait SkillJudge: Send + Sync {
    async fn complete(&self, system: &str, user: &str) -> Result<String>;

    /// Model name for the judge log line.
    fn model(&self) -> String {
        "unknown".to_owned()
    }
}

struct SidecarJudge(crate::sidecar::Sidecar);

#[async_trait::async_trait]
impl SkillJudge for SidecarJudge {
    async fn complete(&self, system: &str, user: &str) -> Result<String> {
        self.0.complete(system, user).await
    }

    fn model(&self) -> String {
        format!("{}:{}", self.0.backend_name(), self.0.model_name())
    }
}

#[cfg(test)]
fn test_judges() -> &'static StdMutex<HashMap<String, Arc<dyn SkillJudge>>> {
    static JUDGES: LazyLock<StdMutex<HashMap<String, Arc<dyn SkillJudge>>>> =
        LazyLock::new(Default::default);
    &JUDGES
}

/// Route one session's judge calls to `judge` instead of the sidecar.
#[cfg(test)]
pub(crate) fn install_test_judge(session_id: &str, judge: Arc<dyn SkillJudge>) {
    test_judges()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(session_id.to_owned(), judge);
}

/// The session's todos as skill advice reads them.
pub(crate) fn todo_view(session_id: &str) -> TodoView {
    TodoView::new(
        crate::todo::load_todos(session_id).unwrap_or_default(),
        crate::todo::load_plan(session_id)
            .ok()
            .and_then(|plan| plan.title),
    )
}

/// Current advice snapshot for a session.
pub(crate) fn snapshot(session_id: &str) -> crate::protocol::SkillAdvice {
    advice::snapshot(session_id, &todo_view(session_id))
}

fn user_text(stored: &StoredMessage) -> Option<String> {
    if stored.role != Role::User || matches!(stored.display_role, Some(StoredDisplayRole::System)) {
        return None;
    }
    let text: Vec<&str> = stored
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. }
                if !text.trim_start().starts_with("<system-reminder>") =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    (!text.is_empty()).then(|| text.join("\n"))
}

impl Agent {
    /// Sessions a user drives. Swarm workers and autonomous runs never get
    /// advice.
    fn skill_advice_eligible(&self) -> bool {
        !self.session.is_swarm_worker() && !self.session.is_agent_started()
    }

    /// Mirror the pinned modes and their declared states into the advice
    /// store. Pinned skills count as used, which resolves a pending
    /// suggestion the user just accepted.
    pub(super) fn sync_skill_advice_pins(&self) {
        if !self.skill_advice_eligible() {
            return;
        }
        if let Err(error) = advice::record_pins(
            self.session.id(),
            &self.current_skills_snapshot(),
            self.session.pinned_skill_names(),
        ) {
            logging::warn(&format!(
                "Skill advice: failed to record pinned modes: {error}"
            ));
        }
    }

    /// The last few completed turns: user text, final assistant text and
    /// tool names.
    fn skill_judge_turns(&self) -> Vec<TurnDigest> {
        let start = self
            .session
            .compaction()
            .as_ref()
            .map_or(0, |state| state.compacted_count);
        let skills = self.current_skills_snapshot();
        let working_dir = self.session.working_dir().map(std::path::Path::new);
        let mut turns: Vec<TurnDigest> = Vec::new();
        for stored in self.session.iter_messages_from(start) {
            if let Some(text) = user_text(stored) {
                turns.push(TurnDigest::new(&text));
                continue;
            }
            let Some(turn) = turns.last_mut() else {
                continue;
            };
            // An answered question is where the user picks a workflow.
            if let Some(answered) = stored.ask.as_deref().and_then(|ask| ask.human_turn()) {
                turn.push_choice(&answered);
            }
            if stored.role != Role::Assistant {
                continue;
            }
            for block in stored.content.iter() {
                match block {
                    ContentBlock::ToolUse { name, input, .. } => {
                        turn.push_tool(name);
                        let read = (name == "read")
                            .then(|| input["file_path"].as_str())
                            .flatten()
                            .map(|path| match working_dir {
                                Some(dir) => dir.join(path),
                                None => std::path::PathBuf::from(path),
                            });
                        if let Some(file) = read.and_then(|path| skills.skill_file_label(&path)) {
                            turn.push_skill_file(&file);
                        }
                    }
                    ContentBlock::Text { text, .. } => turn.set_reply(text),
                    _ => {}
                }
            }
        }
        let skip = turns.len().saturating_sub(DIGEST_TURNS);
        turns.split_off(skip)
    }

    /// Count this completed turn and, when the judge is due, return its
    /// request and backend. Only reads in-memory state and the small advice
    /// store, so the lock is held briefly.
    pub(super) fn plan_skill_judge(
        &self,
        config: &crate::config::SkillSuggestionsConfig,
    ) -> Result<Option<(JudgeRequest, Arc<dyn SkillJudge>)>> {
        if !self.skill_advice_eligible() {
            return Ok(None);
        }
        self.sync_skill_advice_pins();
        let session_id = self.session.id();
        // The automatic sidecar can fall back to the process-wide key, not
        // the labelled account that now owns this conversation.
        if self.session.routed_key_account().is_some()
            && config.model.is_none()
            && self
                .session
                .effective_agent_model(
                    "memory",
                    crate::config::config().agents.memory_model.clone(),
                )
                .is_none_or(|model| model == "inherit")
        {
            return Ok(None);
        }
        let request = advice::plan_judge(
            session_id,
            config.every_turns,
            &todo_view(session_id),
            &self.current_skills_snapshot(),
            self.active_skill.as_deref(),
            || self.skill_judge_turns(),
        )?;
        Ok(request.map(|request| (request, self.skill_judge(config.model.as_deref()))))
    }

    fn skill_judge(&self, model: Option<&str>) -> Arc<dyn SkillJudge> {
        #[cfg(test)]
        if let Some(judge) = test_judges()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(self.session.id())
            .cloned()
        {
            return judge;
        }
        let sidecar = match model.map(|model| (model, crate::provider::provider_for_model(model))) {
            Some((model, Some("openai"))) => {
                crate::sidecar::Sidecar::with_openai_model(model, None)
            }
            Some((model, Some("claude"))) => crate::sidecar::Sidecar::with_claude_model(model),
            _ => crate::sidecar::Sidecar::for_session(&self.session),
        };
        Arc::new(SidecarJudge(sidecar))
    }
}

/// Reply keys the connection removes and turns into the turn it starts.
pub(crate) const NEXT_PROMPT: &str = "next_prompt";
pub(crate) const NEXT_SYSTEM_REMINDER: &str = "next_system_reminder";

/// Count a completed user-driven turn and, when due, run the judge on a
/// detached task. Never blocks the caller. Failures are logged and dropped.
pub(crate) fn after_user_turn(agent: Arc<tokio::sync::Mutex<Agent>>, session_id: String) {
    let config = crate::config::config().skill_suggestions.clone();
    if !config.enabled {
        return;
    }
    tokio::spawn(async move {
        let planned = agent.lock().await.plan_skill_judge(&config);
        match planned {
            Ok(Some((request, judge))) => {
                let started = std::time::Instant::now();
                let reply = judge
                    .complete(request.system_prompt(), request.user_prompt())
                    .await;
                // One line per run; never the digest.
                logging::info(&request.finish(
                    &session_id,
                    &judge.model(),
                    started.elapsed(),
                    reply,
                    config.min_confidence,
                ));
            }
            Ok(None) => {}
            Err(error) => logging::info(&format!(
                "Skill judge: session={session_id} skipped: {error:#}"
            )),
        }
    });
}
