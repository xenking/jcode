use std::collections::HashMap;

use crate::session::Session;
use jcode_session_types::{SpawnUsage, SwarmUsage};

/// Aggregate the same durable usage that the worker budget reads. The caller
/// snapshots report-back chains before opening any session files.
pub(crate) async fn load(chains: Vec<(String, Vec<String>)>) -> HashMap<String, SwarmUsage> {
    match tokio::task::spawn_blocking(move || {
        let mut usage = HashMap::<String, SwarmUsage>::new();
        for (id, ancestors) in chains {
            let Some(own) = own_usage(&id) else { continue };
            let member = usage.entry(id).or_default();
            member.own = own;
            member.subtree.include(own);
            for ancestor in ancestors {
                usage.entry(ancestor).or_default().subtree.include(own);
            }
        }
        usage
    })
    .await
    {
        Ok(usage) => usage,
        Err(error) => {
            crate::logging::warn(&format!("could not load swarm usage: {error}"));
            HashMap::new()
        }
    }
}

fn own_usage(id: &str) -> Option<SpawnUsage> {
    match Session::load_startup_stub(id) {
        Ok(session) if session.spawn_grant().is_some() => Some(session.spawn_usage()),
        Ok(_) => legacy_usage(id),
        Err(error) if crate::session::session_exists(id) => {
            crate::logging::warn(&format!("cannot recover swarm usage for {id}: {error}"));
            None
        }
        Err(_) => None,
    }
}

fn legacy_usage(id: &str) -> Option<SpawnUsage> {
    match Session::load(id) {
        Ok(session) => {
            let usage = session.token_usage_totals();
            Some(SpawnUsage {
                requests: u64::try_from(usage.messages_with_token_usage)
                    .unwrap_or(u64::MAX)
                    .saturating_add(usage.unknown_attempts),
                prompt_tokens: usage.cache_prompt_tokens.unwrap_or(usage.input_tokens),
                output_tokens: usage.output_tokens,
                // Legacy transcript usage has counts but no per-attempt
                // serving credential, resolved model, or tier.
                unpriced_attempts: u64::try_from(usage.messages_with_token_usage)
                    .unwrap_or(u64::MAX),
                unknown_cost_attempts: usage.unknown_attempts,
                ..Default::default()
            })
        }
        Err(error) => {
            crate::logging::warn(&format!(
                "cannot read historical swarm usage for {id}: {error}"
            ));
            None
        }
    }
}
