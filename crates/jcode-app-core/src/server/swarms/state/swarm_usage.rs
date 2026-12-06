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
        Ok(session) if session.spawn_grant().is_some() || !session.spawn_usage().is_empty() => {
            Some(session.spawn_usage())
        }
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
        Ok(session) => Some(session.historical_spawn_usage()),
        Err(error) => {
            crate::logging::warn(&format!(
                "cannot read historical swarm usage for {id}: {error}"
            ));
            None
        }
    }
}
