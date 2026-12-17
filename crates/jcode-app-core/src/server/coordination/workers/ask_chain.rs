//! Where a headless session's `ask` goes: up its spawn chain.
//!
//! A worker spawned by the swarm runs its turns on the daemon with no attached
//! client. Its questions are shown in the swarm root's session and wait there
//! for a person. The registry owns the questions; the swarm provides ancestry.

use super::SwarmMember;
use crate::tool::interactive::SpawnInfo;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

type SwarmMembers = Arc<RwLock<HashMap<String, SwarmMember>>>;

/// Make `session_id`'s spawners known to the ask registry. Idempotent, so
/// reload revival and repeated spawn paths can all call it.
pub(crate) fn register(session_id: &str, members: SwarmMembers) {
    crate::tool::interactive::set_spawn_chain(
        session_id,
        Arc::new(move |session: &str| {
            let members = Arc::clone(&members);
            let session = session.to_string();
            Box::pin(async move {
                let members = members.read().await;
                let ancestors = super::swarm_ancestry::swarm_ancestors(&members, &session);
                let label = if ancestors.len() > 1 {
                    Some(
                        ancestors
                            .iter()
                            .rev()
                            .map(String::as_str)
                            .chain(std::iter::once(session.as_str()))
                            .map(|id| {
                                crate::tool::interactive::worker_name(
                                    id,
                                    members.get(id).and_then(|m| {
                                        m.task_label.as_deref().or(m.friendly_name.as_deref())
                                    }),
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(" > "),
                    )
                } else {
                    members.get(&session).and_then(|m| m.task_label.clone())
                };
                SpawnInfo { ancestors, label }
            })
        }),
    );
}

/// A stopped or removed worker can never consume its questions: withdraw them
/// so no card outlives the call that asked it.
pub(crate) fn withdraw_worker(session_id: &str) {
    crate::tool::interactive::withdraw(session_id);
}

pub(in crate::server) const WAITING_ON_OWNER: &str = "waiting_on_owner";

pub(in crate::server) fn owner_wait_detail(worker: &str, coordinator: &str) -> Option<String> {
    let ids = crate::tool::interactive::worker_question_ids(worker, coordinator);
    (!ids.is_empty()).then(|| format!("Owner answer needed for {}", ids.join(", ")))
}

pub(super) async fn attached_owner_available(members: &SwarmMembers, session_id: &str) {
    // A stopped owner is not woken by a client looking at it, and its
    // descendants' interrupted asks have nowhere to be shown.
    if crate::turn_activity::session_is_stopped(session_id) {
        return;
    }
    super::reload_recovery::ask_owner_available(session_id);
    let workers = {
        let members = members.read().await;
        members
            .keys()
            .filter(|id| id.as_str() != session_id)
            .filter(|id| {
                super::swarm_ancestry::swarm_ancestors(&members, id)
                    .iter()
                    .any(|ancestor| ancestor == session_id)
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    for id in workers {
        super::reload_recovery::ask_owner_available(&id);
    }
}

#[cfg(test)]
pub(in crate::server) mod tests {
    use super::*;
    use crate::protocol::ServerEvent;
    use tokio::sync::mpsc;

    pub(in crate::server) fn member(
        session_id: &str,
        role: &str,
        is_headless: bool,
        report_back_to: Option<&str>,
    ) -> (SwarmMember, mpsc::UnboundedReceiver<ServerEvent>) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        (
            SwarmMember {
                session_id: session_id.to_string(),
                event_tx,
                event_txs: HashMap::new(),
                working_dir: None,
                swarm_id: Some("swarm-ask-chain".to_string()),
                swarm_enabled: true,
                status: "running".to_string(),
                detail: None,
                task_label: Some("parser".to_string()),
                friendly_name: Some(format!("name-{session_id}")),
                report_back_to_session_id: report_back_to.map(str::to_string),
                latest_completion_report: None,
                role: role.to_string(),
                joined_at: std::time::Instant::now(),
                last_status_change: std::time::Instant::now(),
                is_headless,
                output_tail: None,
                todo_progress: None,
                todo_items: Vec::new(),
                runtime: crate::protocol::SwarmMemberRuntime::default(),
            },
            event_rx,
        )
    }

    use crate::protocol::{AskKind, AskQuestion};
    use crate::tool::interactive::{AskRequest, ask, attach, worker_name};

    /// The text of the card the root client is shown for a worker's ask.
    async fn card_text(worker: &str, label: Option<&str>) -> String {
        let root = format!("{worker}-root");
        let (worker_member, _events) = member(worker, "agent", true, Some(&root));
        let members: SwarmMembers = Default::default();
        members.write().await.insert(
            worker.to_string(),
            SwarmMember {
                task_label: label.map(str::to_string),
                ..worker_member
            },
        );
        register(worker, members);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _client = attach(&root, tx);
        let waiter = tokio::spawn(ask(AskRequest {
            requester: worker.to_string(),
            call: format!("{worker}-call"),
            questions: vec![AskQuestion {
                question: "Which?".into(),
                header: None,
                options: Vec::new(),
                multi_select: false,
                allow_other: false,
                approval: None,
            }],
            kind: AskKind::Question,
            chain: None,
            direct: None,
            attach_wait: None,
            parks_turn: false,
        }));
        let shown = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("the worker's card reaches the root client")
            .unwrap();
        let text = shown.ask_questions.unwrap().to_string();
        assert_eq!(shown.ask_requester_label, Some(worker_name(worker, label)));
        waiter.abort();
        withdraw_worker(worker);
        text
    }

    #[tokio::test]
    async fn a_workers_card_names_the_label_its_spawner_gave_it() {
        let text = card_text("session_vole_1_a", Some("parser rewrite")).await;
        assert!(
            text.contains(r#"Worker \"parser rewrite\": Which?"#),
            "{text}"
        );
    }

    #[tokio::test]
    async fn an_unlabelled_workers_card_names_its_generated_name() {
        let text = card_text("session_otter_1_b", None).await;
        assert!(text.contains(r#"Worker \"otter\": Which?"#), "{text}");
    }
}
