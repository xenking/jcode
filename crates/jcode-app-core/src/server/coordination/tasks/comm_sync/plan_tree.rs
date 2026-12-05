use std::collections::HashMap;

use crate::protocol::SwarmPlanNode;
use crate::server::{SwarmMember, swarm_ancestry::swarm_ancestors};

pub(super) fn snapshot(
    members: &HashMap<String, SwarmMember>,
    requester: &str,
) -> Vec<SwarmPlanNode> {
    let mut nodes = Vec::new();
    for member in members.values() {
        let mut path = Vec::new();
        if member.session_id != requester {
            let chain = swarm_ancestors(members, &member.session_id);
            let Some(depth) = chain.iter().position(|ancestor| ancestor == requester) else {
                continue;
            };
            path.extend(chain[..depth].iter().rev().cloned());
            path.push(member.session_id.clone());
        }
        let node = SwarmPlanNode {
            session_id: member.session_id.clone(),
            label: member
                .task_label
                .clone()
                .or_else(|| member.friendly_name.clone()),
            depth: path.len(),
            status: member.status.clone(),
            todo_progress: member.todo_progress,
            todo_items: member.todo_items.clone(),
        };
        nodes.push((path, node));
    }
    nodes.sort_by(|(a, _), (b, _)| a.cmp(b));
    nodes.into_iter().map(|(_, node)| node).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_grant_plan_tree_keeps_subplans_separate_and_ordered() {
        let mut members = HashMap::new();
        for (id, parent) in [
            ("root", None),
            ("lead", Some("root")),
            ("worker", Some("lead")),
            ("sibling", Some("root")),
        ] {
            let (mut member, _events) =
                crate::server::ask_chain::tests::member(id, "agent", true, parent);
            member.todo_progress = Some((0, 1));
            if parent.is_some() {
                member.runtime.spawn_grant = Some(Default::default());
            }
            members.insert(id.to_owned(), member);
        }
        let full = snapshot(&members, "root");
        assert_eq!(
            full.iter()
                .map(|node| (node.session_id.as_str(), node.depth))
                .collect::<Vec<_>>(),
            [("root", 0), ("lead", 1), ("worker", 2), ("sibling", 1)]
        );
        let sub = snapshot(&members, "lead");
        assert_eq!(
            sub.iter()
                .map(|node| (node.session_id.as_str(), node.depth))
                .collect::<Vec<_>>(),
            [("lead", 0), ("worker", 1)]
        );
        assert!(crate::server::swarm_ancestry::visible_to(
            &members, "lead", "worker"
        ));
        assert!(!crate::server::swarm_ancestry::visible_to(
            &members, "lead", "sibling"
        ));
    }
}
