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
        let provider_key = self.session.provider_key().unwrap_or(self.provider.name());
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
