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
}

struct SidecarJudge(crate::sidecar::Sidecar);

#[async_trait::async_trait]
impl SkillJudge for SidecarJudge {
    async fn complete(&self, system: &str, user: &str) -> Result<String> {
        self.0.complete(system, user).await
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
        let mut turns: Vec<TurnDigest> = Vec::new();
        for stored in self.session.iter_messages_from(start) {
            if let Some(text) = user_text(stored) {
                turns.push(TurnDigest::new(&text));
                continue;
            }
            let Some(turn) = turns.last_mut() else {
                continue;
            };
            if stored.role != Role::Assistant {
                continue;
            }
            for block in stored.content.iter() {
                match block {
                    ContentBlock::ToolUse { name, .. } => turn.push_tool(name),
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
    fn plan_skill_judge(
        &self,
        config: &crate::config::SkillSuggestionsConfig,
    ) -> Result<Option<(JudgeRequest, Arc<dyn SkillJudge>)>> {
        if !self.skill_advice_eligible() {
            return Ok(None);
        }
        self.sync_skill_advice_pins();
        let session_id = self.session.id();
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

impl Agent {
    /// The `skill_suggestion accept <id>` runtime command. A mode joins the
    /// pinned set after the modes already pinned. Any other skill leaves the
    /// pinned set alone and applies to the current task only, through a
    /// one-off reminder on the turn the connection starts from
    /// [`NEXT_PROMPT`] and [`NEXT_SYSTEM_REMINDER`]. An unknown or stale id
    /// changes nothing and starts no turn.
    pub(crate) fn accept_skill_suggestion(
        &mut self,
        id: &str,
    ) -> Result<(serde_json::Value, String)> {
        let session_id = self.session.id().to_owned();
        let Some(name) = advice::accept(&session_id, id)? else {
            let mut data = serde_json::to_value(snapshot(&session_id))?;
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
        let mut data = serde_json::to_value(snapshot(&session_id))?;
        data["changed"] = serde_json::json!(true);
        data["accepted"] = serde_json::json!({"skill": name, "is_mode": is_mode});
        data["pinned_skills"] = serde_json::json!(self.session.pinned_skill_names());
        data[NEXT_PROMPT] = serde_json::json!(prompt);
        if let Some(reminder) = reminder {
            data[NEXT_SYSTEM_REMINDER] = serde_json::json!(reminder);
        }
        Ok((data, message))
    }
}

/// Count a completed user-driven turn and, when due, run the judge on a
/// detached task. Never blocks the caller. Failures are logged and dropped.
pub(crate) fn after_user_turn(agent: Arc<tokio::sync::Mutex<Agent>>, session_id: String) {
    let config = crate::config::config().skill_suggestions.clone();
    if !config.enabled {
        return;
    }
    tokio::spawn(async move {
        let planned = agent.lock().await.plan_skill_judge(&config);
        let result = match planned {
            Ok(Some((request, judge))) => {
                match judge
                    .complete(request.system_prompt(), request.user_prompt())
                    .await
                {
                    Ok(reply) => request.apply(&session_id, &reply, config.min_confidence),
                    Err(error) => Err(error),
                }
            }
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            logging::info(&format!(
                "Skill advice: judge skipped for {session_id}: {error:#}"
            ));
        }
    });
}
