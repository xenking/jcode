use anyhow::{Result, ensure};
use jcode_session_types::SpawnModelPolicy;

use super::worker_route_allowed;

pub(crate) fn narrow(
    inherited: Option<&SpawnModelPolicy>,
    allowlists: [&[String]; 2],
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
