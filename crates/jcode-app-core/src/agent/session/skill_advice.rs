//! Skill advice glue: mirror pinned modes into the advice store, build the
//! judge digest, and run the background judge after a user-driven turn.
//!
//! The judge runs on its own task after the turn has finished. It holds the
//! agent lock only to copy a digest, never during the sidecar call, and its
//! result goes to the advice store, never into the session transcript.

use super::*;
use crate::skill::advice::{self, AdviceState, JudgeInput, TurnDigest};

/// Completed turns the judge reads.
const DIGEST_TURNS: usize = 4;
const USER_BYTES: usize = 500;
const ASSISTANT_BYTES: usize = 700;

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

fn judge_for(session: &Session, model: Option<&str>) -> Arc<dyn SkillJudge> {
    #[cfg(test)]
    if let Some(judge) = test_judges()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(session.id())
        .cloned()
    {
        return judge;
    }
    let sidecar = match model.map(|model| (model, crate::provider::provider_for_model(model))) {
        Some((model, Some("openai"))) => crate::sidecar::Sidecar::with_openai_model(model, None),
        Some((model, Some("claude"))) => crate::sidecar::Sidecar::with_claude_model(model),
        _ => crate::sidecar::Sidecar::for_session(session),
    };
    Arc::new(SidecarJudge(sidecar))
}

fn user_text(stored: &StoredMessage) -> Option<String> {
    if stored.role != Role::User || matches!(stored.display_role, Some(StoredDisplayRole::System))
    {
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
        let modes = advice::pinned_modes(
            &self.current_skills_snapshot(),
            self.session.pinned_skill_names(),
        );
        if let Err(error) = advice::update(self.session.id(), |state| state.sync_pins(modes)) {
            logging::warn(&format!("Skill advice: failed to record pinned modes: {error}"));
        }
    }

    /// The last few completed turns: user text, final assistant text and
    /// tool names, truncated.
    fn skill_judge_turns(&self) -> Vec<TurnDigest> {
        let start = self
            .session
            .compaction()
            .as_ref()
            .map_or(0, |state| state.compacted_count);
        let mut turns: Vec<TurnDigest> = Vec::new();
        for stored in self.session.iter_messages_from(start) {
            if let Some(text) = user_text(stored) {
                turns.push(TurnDigest {
                    user: crate::util::truncate_str(&text, USER_BYTES).to_owned(),
                    ..TurnDigest::default()
                });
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
                    ContentBlock::ToolUse { name, .. } => turn.tools.push(name.clone()),
                    ContentBlock::Text { text, .. } if !text.trim().is_empty() => {
                        turn.assistant =
                            crate::util::truncate_str(text, ASSISTANT_BYTES).to_owned();
                    }
                    _ => {}
                }
            }
        }
        let skip = turns.len().saturating_sub(DIGEST_TURNS);
        turns.split_off(skip)
    }

    fn skill_judge_input(&self, state: &AdviceState, task: &str) -> JudgeInput {
        let registry = self.current_skills_snapshot();
        let mut excluded = state.excluded(task);
        excluded.extend(self.active_skill.iter().cloned());
        JudgeInput {
            turns: self.skill_judge_turns(),
            candidates: advice::candidates(&registry, state.modes(), &excluded),
            modes: state.modes().to_vec(),
            used: state.used(),
            dismissed: state.dismissed_for(task),
        }
    }
}

/// Count a completed user-driven turn and, when due, run the judge on a
/// detached task. Never blocks the caller.
pub(crate) fn after_user_turn(agent: Arc<tokio::sync::Mutex<Agent>>, session_id: String) {
    let config = crate::config::config().skill_suggestions.clone();
    if !config.enabled {
        return;
    }
    tokio::spawn(async move {
        if let Err(error) = run_judge(agent, &session_id, &config).await {
            logging::info(&format!(
                "Skill advice: judge skipped for {session_id}: {error:#}"
            ));
        }
    });
}

async fn run_judge(
    agent: Arc<tokio::sync::Mutex<Agent>>,
    session_id: &str,
    config: &crate::config::SkillSuggestionsConfig,
) -> Result<()> {
    if !agent.lock().await.skill_advice_eligible() {
        return Ok(());
    }
    let task = advice::task_key(session_id);
    if !advice::update(session_id, |state| state.note_turn(config.every_turns, &task))? {
        return Ok(());
    }
    let (input, judge) = {
        let agent = agent.lock().await;
        agent.sync_skill_advice_pins();
        let state = advice::load(session_id);
        let input = agent.skill_judge_input(&state, &task);
        if !input.has_work(state.is_muted()) {
            return Ok(());
        }
        (input, judge_for(&agent.session, config.model.as_deref()))
    };
    let (system, user) = advice::render_prompt(&input);
    let verdict = advice::parse_verdict(&judge.complete(system, &user).await?)?;
    advice::update(session_id, |state| {
        state.apply_verdict(&verdict, &input.candidates, config.min_confidence, &task)
    })?;
    Ok(())
}
