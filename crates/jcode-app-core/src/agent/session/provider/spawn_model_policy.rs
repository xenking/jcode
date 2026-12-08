use anyhow::{Result, ensure};
use jcode_session_types::SpawnModelPolicy;

use super::{Agent, worker_route_allowed};

impl Agent {
    /// Refuse a swarm worker turn on a route outside `agents.spawn_allowed_models`.
    /// Every switch path (spawn, account failover, model fallback, resume of an
    /// older session) ends here before a request, so a worker can never spend
    /// on a model the user did not allow, whatever moved it there.
    pub(in crate::agent) fn enforce_worker_model(&self) -> Result<()> {
        if !self.session.is_swarm_worker() {
            return Ok(());
        }
        let provider_key = self.serving_provider_key().unwrap_or(self.provider.name());
        self.validate_granted_worker_route(provider_key, &self.provider_model())
    }

    pub(super) fn validate_granted_worker_route(
        &self,
        provider_key: &str,
        model: &str,
    ) -> Result<()> {
        Self::validate_worker_route(provider_key, model)?;
        if let Some(grant) = self.session.spawn_grant() {
            check_route(&grant.model_policy, provider_key, model)?;
        }
        Ok(())
    }

    pub(super) fn validate_granted_worker_effort(&self, effort: Option<&str>) -> Result<()> {
        if let Some(grant) = self.session.spawn_grant() {
            check_effort(&grant.model_policy, effort)?;
        }
        Ok(())
    }

    pub(crate) fn validate_worker_route(provider_key: &str, model: &str) -> Result<()> {
        let allowed = &crate::config::config().agents.spawn_allowed_models;
        if worker_route_allowed(allowed, provider_key, model) {
            return Ok(());
        }
        anyhow::bail!(
            "Swarm worker refused to run on {provider_key}:{model}: not in agents.spawn_allowed_models ({})",
            allowed.join(", ")
        )
    }

    pub(crate) fn enforce_worker_request(&self) -> Result<()> {
        if !self.session.is_swarm_worker() {
            return Ok(());
        }
        self.enforce_worker_model()?;
        self.enforce_worker_effort()?;
        self.validate_granted_worker_effort(self.provider.reasoning_effort().as_deref())?;
        let speed = self.provider.speed_mode();
        self.ensure_worker_speed_allowed(speed)?;
        let model = self.provider_model();
        if speed == jcode_provider_core::SpeedMode::Standard
            && !crate::session::WorkerModelApproval::required_for(&model)
        {
            return Ok(());
        }
        let effort = self.provider.reasoning_effort();
        anyhow::ensure!(
            self.session
                .is_worker_model_approved(&model, self.provider.name(), effort.as_deref()),
            "Swarm worker refused to run {model} at {} without matching owner approval",
            effort.as_deref().unwrap_or("unknown effort")
        );
        Ok(())
    }

    /// Validate a swarm worker retune before the live provider switches, and
    /// return the effort to apply afterwards. A retune that names no effort
    /// keeps the worker's policy: its current effort, else the spawn chain
    /// (profile, `agents.swarm_effort`, default), fitted to the target model's
    /// effort ladder and clamped by its caps and pool rules.
    pub(crate) fn preview_swarm_retune(
        &self,
        model: &str,
        effort: Option<&str>,
    ) -> Result<Option<String>> {
        use jcode_provider_core::SpeedMode;
        let candidate = self.provider.fork();
        crate::provider::set_model_with_auth_refresh(candidate.as_ref(), model)?;
        let speed = self.session.speed_state().selection.filter(|choice| {
            choice.mode != SpeedMode::Standard
                && choice.model == candidate.model()
                && candidate.speed_route_identity().as_deref() == Some(choice.route.as_str())
        });
        let candidate_model = candidate.model();
        let candidate_model = candidate
            .explicit_provider_pin_for_current_model()
            .map(|pin| format!("{candidate_model}@{pin}"))
            .unwrap_or(candidate_model);
        let provider_key = crate::provider::MultiProvider::session_provider_key_after_model_switch(
            model,
            candidate.name(),
            self.session.provider_key(),
        );
        self.validate_granted_worker_route(
            provider_key.as_deref().unwrap_or_else(|| candidate.name()),
            &candidate_model,
        )?;
        let (applied, expected) = match effort.map(str::trim).filter(|effort| !effort.is_empty()) {
            Some(requested) => {
                let capped = Self::worker_effort_for_provider(
                    candidate.as_ref(),
                    provider_key.as_deref(),
                    requested,
                )?;
                candidate.set_reasoning_effort(&capped)?;
                // The provider may normalize what it stores.
                let stored = candidate.reasoning_effort();
                (Some(capped), stored)
            }
            None => {
                let kept = self.kept_retune_effort(candidate.as_ref(), provider_key.as_deref())?;
                // The provider may normalize the effort and can even change
                // models with it, so validate what the candidate now reports.
                let expected = candidate.reasoning_effort();
                (kept, expected)
            }
        };
        let candidate_model = candidate.model();
        if let Some(choice) = &speed {
            anyhow::ensure!(
                choice.model == candidate_model
                    && candidate.speed_route_identity().as_deref() == Some(choice.route.as_str())
                    && Self::cap_worker_speed(
                        candidate.as_ref(),
                        provider_key.as_deref(),
                        choice.mode
                    ) == choice.mode
                    && self.session.is_worker_speed_approved(choice),
                "This retune would invalidate the worker's approved speed. Select Standard before retuning."
            );
        }
        self.validate_granted_worker_route(
            provider_key.as_deref().unwrap_or_else(|| candidate.name()),
            &candidate_model,
        )?;
        self.validate_granted_worker_effort(expected.as_deref())?;
        anyhow::ensure!(
            (speed.is_none()
                && !crate::session::WorkerModelApproval::required_for(&candidate_model))
                || self.session.is_worker_model_approved(
                    &candidate_model,
                    candidate.name(),
                    expected.as_deref(),
                ),
            "This model and effort require matching owner approval for this worker"
        );
        Ok(applied)
    }

    /// Effort a silent retune keeps, applied to the candidate. `None` when the
    /// target advertises no effort ladder, leaving the provider's own state.
    fn kept_retune_effort(
        &self,
        candidate: &dyn crate::provider::Provider,
        provider_key: Option<&str>,
    ) -> Result<Option<String>> {
        let available = candidate.available_efforts();
        if available.is_empty() {
            return Ok(None);
        }
        let agents = &crate::config::config().agents;
        let wanted = self.provider.reasoning_effort().or_else(|| {
            let profile_effort = self.agent_profile().and_then(|name| {
                match crate::agent_profile::resolve_profile(name, agents) {
                    Ok(profile) => profile.effort,
                    Err(error) => {
                        crate::logging::warn(&format!(
                            "[agent_profile] silent retune uses the spawn effort fallback: {error}"
                        ));
                        None
                    }
                }
            });
            resolve_swarm_spawn_effort(profile_effort.as_deref(), agents.swarm_effort.as_deref())
        });
        let Some(wanted) = wanted else {
            return Ok(None);
        };
        let capped = Self::worker_effort_for_provider(candidate, provider_key, &wanted)?;
        let fitted = nearest_supported_effort(&available, &capped);
        candidate.set_reasoning_effort(&fitted)?;
        Ok(Some(fitted))
    }
}

/// Nearest level `available` can express at or below `requested`: the request
/// itself, else the closest lower level, else the lowest available. Keeps a
/// retuned worker's policy on a model with a shorter effort ladder instead of
/// failing the switch.
fn nearest_supported_effort(available: &[&str], requested: &str) -> String {
    if available.is_empty() || available.contains(&requested) {
        return requested.to_string();
    }
    // Swarm sentinels are not rungs; their policy is the root swarm effort.
    let requested = crate::prompt::swarm_root_reasoning_effort(requested).unwrap_or(requested);
    let Some(wanted) = jcode_provider_core::reasoning_effort_rank(requested) else {
        return requested.to_string();
    };
    let ranked = || {
        available.iter().filter_map(|level| {
            jcode_provider_core::reasoning_effort_rank(level).map(|rank| (rank, *level))
        })
    };
    ranked()
        .filter(|(rank, _)| *rank <= wanted)
        .max_by_key(|(rank, _)| *rank)
        .or_else(|| ranked().min_by_key(|(rank, _)| *rank))
        .map(|(_, level)| level.to_string())
        .unwrap_or_else(|| requested.to_string())
}

/// Reasoning effort for spawned swarm workers when neither the request nor
/// `agents.swarm_effort` sets one.
pub(crate) const DEFAULT_SWARM_WORKER_EFFORT: &str = "low";

/// Reasoning effort for a swarm worker when the request, the profile, and
/// `agents.swarm_effort` are all silent. Spawns pass their requested effort
/// first; a retune passes the worker's current effort.
pub(crate) fn resolve_swarm_spawn_effort(
    requested_effort: Option<&str>,
    configured_swarm_effort: Option<&str>,
) -> Option<String> {
    let clean = |effort: Option<&str>| {
        effort
            .map(str::trim)
            .filter(|effort| !effort.is_empty())
            .map(str::to_string)
    };
    clean(requested_effort)
        .or_else(|| clean(configured_swarm_effort))
        .or_else(|| Some(DEFAULT_SWARM_WORKER_EFFORT.to_string()))
}

pub(crate) fn narrow<const N: usize>(
    inherited: Option<&SpawnModelPolicy>,
    allowlists: [&[String]; N],
    effort_cap: Option<&str>,
) -> Result<SpawnModelPolicy> {
    let mut policy = inherited.map_or_else(SpawnModelPolicy::default, Clone::clone);
    for allowlist in allowlists {
        if !allowlist.is_empty() && !policy.route_allowlists.iter().any(|list| list == allowlist) {
            policy.route_allowlists.push(allowlist.to_vec());
        }
    }
    if let Some(cap) = effort_cap {
        let candidate = effort_rank(cap)?;
        let inherited = policy.effort_cap.as_deref().map(effort_rank).transpose()?;
        if inherited.is_none_or(|rank| candidate < rank) {
            policy.effort_cap = Some(cap.to_owned());
        }
    }
    Ok(policy)
}

pub(crate) fn check_route(policy: &SpawnModelPolicy, provider: &str, model: &str) -> Result<()> {
    ensure!(
        policy
            .route_allowlists
            .iter()
            .all(|allowlist| worker_route_allowed(allowlist, provider, model)),
        "swarm worker route {provider}:{model} is outside its spawn grant"
    );
    Ok(())
}

pub(crate) fn check_effort(policy: &SpawnModelPolicy, effort: Option<&str>) -> Result<()> {
    if let Some(cap) = policy.effort_cap.as_deref() {
        let cap_rank = effort_rank(cap)?;
        ensure!(
            effort
                .and_then(jcode_provider_core::reasoning_effort_rank)
                .is_some_and(|rank| rank <= cap_rank),
            "swarm worker effort exceeds its spawn grant cap `{cap}`"
        );
    }
    Ok(())
}

fn effort_rank(effort: &str) -> Result<u8> {
    jcode_provider_core::reasoning_effort_rank(effort)
        .ok_or_else(|| anyhow::anyhow!("invalid nesting effort cap `{effort}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_model_policy_intersects_inheritance_and_config() -> Result<()> {
        let parent = narrow(None, [&["openai:model".into()], &[]], Some("low"))?;
        let child = narrow(
            Some(&parent),
            [
                &["model".into(), "other".into()],
                &["openai-oauth:model".into()],
            ],
            Some("high"),
        )?;
        assert!(check_route(&child, "openai-oauth", "model").is_ok());
        assert!(check_route(&child, "openai", "model").is_err());
        assert!(check_route(&child, "openai-oauth", "other").is_err());
        assert!(check_effort(&child, Some("low")).is_ok());
        assert!(check_effort(&child, Some("high")).is_err());
        assert!(check_effort(&child, None).is_err());
        Ok(())
    }
}
