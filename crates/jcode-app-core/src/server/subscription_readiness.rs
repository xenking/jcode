use super::*;

pub(super) fn prewarm_idle_agent(agent: &Arc<Mutex<Agent>>) -> bool {
    // Poll local preparation once, without holding the agent across a yield.
    // If a registry/provider lock would wait, abandon this optional attempt.
    // Only the provider's network task can outlive this call.
    let Ok(guard) = agent.try_lock() else {
        return false;
    };
    guard.prewarm_provider().now_or_never().is_some()
}
