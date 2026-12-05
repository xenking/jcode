use crate::protocol::{AskKind, AskOption, AskQuestion, ServerEvent};
use crate::server::live_turn::{LiveTurnSwarmContext, accept_live_wake};
use crate::server::{SessionAgents, SessionInterruptQueues, queue_soft_interrupt_for_session};
use crate::tool::interactive::{self, AskRequest};
use anyhow::{Context, Result, ensure};
use jcode_agent_runtime::SoftInterruptSource;
use jcode_base::worker_budget;
use jcode_session_types::budget::{BudgetAction, BudgetDecision, BudgetRequest, BudgetWake};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{RwLock, mpsc};

#[derive(Clone)]
pub(in crate::server) struct Delivery {
    sessions: SessionAgents,
    swarm: LiveTurnSwarmContext,
    interrupts: SessionInterruptQueues,
    roots: Arc<RwLock<HashMap<String, String>>>,
}

impl Delivery {
    pub(in crate::server) fn new(
        sessions: &SessionAgents,
        swarm: LiveTurnSwarmContext,
        interrupts: &SessionInterruptQueues,
        roots: &Arc<RwLock<HashMap<String, String>>>,
    ) -> Self {
        Self {
            sessions: Arc::clone(sessions),
            swarm,
            interrupts: Arc::clone(interrupts),
            roots: Arc::clone(roots),
        }
    }

    pub(in crate::server) async fn handle(
        &self,
        id: u64,
        session: &str,
        action: BudgetAction,
        reply: &mpsc::UnboundedSender<ServerEvent>,
    ) {
        let response = match self.execute(session, action).await {
            Ok(data) => ServerEvent::RuntimeCommandResult {
                id,
                command: "worker_budget".into(),
                message: data.to_string(),
                data,
            },
            Err(error) => ServerEvent::Error {
                id,
                message: format!("{error:#}"),
                retry_after_secs: None,
            },
        };
        crate::server::client_writer::send_client_event_best_effort(
            reply,
            response,
            "worker budget",
        );
    }

    pub(in crate::server) fn resume_pending(self) {
        tokio::spawn(async move {
            let requests = match worker_budget::pending_requests() {
                Ok(requests) => requests,
                Err(error) => {
                    crate::logging::warn(&format!("Could not restore budget requests: {error:#}"));
                    return;
                }
            };
            for mut request in requests {
                let Ok((coordinator, live)) = self.coordinator(&request.worker).await else {
                    continue;
                };
                if coordinator != request.coordinator {
                    request.coordinator = coordinator;
                    let previous = std::mem::replace(&mut request.id, crate::id::new_id("budget"));
                    request = match worker_budget::reroute(&previous, request) {
                        Ok(Some(request)) => request,
                        Ok(None) => continue,
                        Err(error) => {
                            crate::logging::warn(&format!(
                                "Could not reroute budget request: {error:#}"
                            ));
                            continue;
                        }
                    };
                }
                if let Err(error) = self.deliver_request(&request, live).await {
                    crate::logging::warn(&format!(
                        "Could not restore budget request {}: {error:#}",
                        request.id
                    ));
                }
            }
        });
    }

    async fn execute(&self, session: &str, action: BudgetAction) -> Result<Value> {
        match action {
            BudgetAction::Request {
                extra,
                reason,
                remaining_work,
            } => {
                let (coordinator, live) = self.coordinator(session).await?;
                let request = worker_budget::submit(BudgetRequest {
                    id: crate::id::new_id("budget"),
                    worker: session.to_owned(),
                    coordinator,
                    extra,
                    reason,
                    remaining_work,
                })?;
                self.deliver_request(&request, live).await?;
                Ok(
                    json!({"status": "pending", "request": request, "next": "End this turn without abandoning the task. You will be woken when your coordinator decides."}),
                )
            }
            BudgetAction::Decide {
                worker,
                request_id,
                decision,
            } => {
                let (coordinator, _) = self.coordinator(&worker).await?;
                ensure!(
                    session == coordinator,
                    "only this worker's coordinator can decide its budget"
                );
                self.decide(&worker, session, request_id.as_deref(), &decision)
                    .await
            }
        }
    }

    async fn deliver_request(&self, request: &BudgetRequest, live: bool) -> Result<()> {
        let attached = interactive::has_reachable_client(&request.coordinator).await;
        let busy = crate::turn_activity::global()
            .snapshot()
            .busy_sessions()
            .contains(&request.coordinator);
        let delivered = live
            && (!attached || busy)
            && self
                .wake(
                    &request.coordinator,
                    BudgetWake::BudgetRequest { request },
                    &request.id,
                )
                .await?;
        if attached || !delivered {
            self.offer_card(request.clone(), delivered && busy);
        }
        Ok(())
    }

    async fn coordinator(&self, worker: &str) -> Result<(String, bool)> {
        let (swarm_id, ancestor) = {
            let members = self.swarm.members.read().await;
            let member = members
                .get(worker)
                .context("budget worker is not in the swarm")?;
            let parent = member
                .report_back_to_session_id
                .as_deref()
                .context("only a spawned worker can request budget")?;
            if members.get(parent).is_some_and(coordinator_available) {
                return Ok((parent.to_owned(), true));
            }
            (
                member.swarm_id.clone(),
                crate::server::swarm_ancestry::swarm_ancestors(&members, worker).pop(),
            )
        };
        let root = match swarm_id {
            Some(swarm_id) => self.roots.read().await.get(&swarm_id).cloned().or(ancestor),
            None => ancestor,
        }
        .context("no coordinator for budget request")?;
        let root_live = self
            .swarm
            .members
            .read()
            .await
            .get(&root)
            .is_some_and(coordinator_available);
        Ok((root, root_live))
    }

    async fn decide(
        &self,
        worker: &str,
        session: &str,
        id: Option<&str>,
        decision: &BudgetDecision,
    ) -> Result<Value> {
        let request = worker_budget::decide(worker, session, id, decision)?;
        let card_id = format!("ask-{}", request.id);
        if interactive::kind_of(&card_id).is_some()
            && let Err(error) =
                interactive::withdraw_ask(session, &card_id, "Budget decision recorded".into())
        {
            crate::logging::debug(&format!(
                "Budget card {card_id} closed concurrently: {error:#}"
            ));
        }
        let wake_id = format!("{}-decision", request.id);
        // Approval is already durable. A wake error must not tell the caller the
        // grant failed, because a retry must never apply it twice.
        let woke = match self
            .wake(
                worker,
                BudgetWake::BudgetDecision {
                    request: &request,
                    outcome: decision,
                },
                &wake_id,
            )
            .await
        {
            Ok(woke) => woke,
            Err(error) => {
                crate::logging::warn(&format!("Could not wake budget worker {worker}: {error:#}"));
                false
            }
        };
        Ok(
            json!({"request_id": request.id, "worker": worker, "outcome": decision, "wake_delivered": woke}),
        )
    }

    async fn wake(&self, target: &str, payload: BudgetWake<'_>, id: &str) -> Result<bool> {
        let guidance = match payload {
            BudgetWake::BudgetRequest { .. } => {
                "Resolve this request with swarm grant_budget or deny_budget. Keep the worker's existing session."
            }
            BudgetWake::BudgetDecision { .. } => {
                "Read the budget decision. Continue the same task if granted, or report the remaining work if denied."
            }
        };
        let content = format!("{}\n{guidance}", serde_json::to_string(&payload)?);
        if accept_live_wake(
            target,
            &content,
            None,
            &self.sessions,
            self.swarm.clone(),
            Some(id.to_owned()),
        )
        .await?
        {
            return Ok(true);
        }
        Ok(queue_soft_interrupt_for_session(
            target,
            content,
            true,
            SoftInterruptSource::System,
            &self.interrupts,
            &self.sessions,
        )
        .await)
    }

    fn offer_card(&self, request: BudgetRequest, after_turn: bool) {
        let delivery = self.clone();
        tokio::spawn(async move {
            if after_turn {
                crate::turn_activity::global()
                    .wait_until_idle(&request.coordinator)
                    .await;
            }
            match worker_budget::is_pending(&request) {
                Ok(true) if interactive::kind_of(&format!("ask-{}", request.id)).is_none() => {}
                Ok(_) => return,
                Err(error) => {
                    crate::logging::warn(&format!(
                        "Could not check budget request {}: {error:#}",
                        request.id
                    ));
                    return;
                }
            }
            let response = interactive::ask(AskRequest {
                requester: request.coordinator.clone(),
                call: request.id.clone(),
                questions: vec![AskQuestion {
                    question: format!(
                        "Grant {} tools and {} seconds to {}?\nReason: {}\nRemaining: {}",
                        request.extra.tool_calls,
                        request.extra.runtime_secs,
                        request.worker,
                        request.reason,
                        request.remaining_work
                    ),
                    header: Some("Budget".into()),
                    options: ["Grant", "Deny"]
                        .into_iter()
                        .map(|label| AskOption {
                            label: label.into(),
                            description: None,
                        })
                        .collect(),
                    multi_select: false,
                    allow_other: false,
                    approval: None,
                }],
                kind: AskKind::Question,
                chain: Some(Vec::new()),
                direct: None,
                attach_wait: None,
                parks_turn: false,
            })
            .await;
            let Ok(response) = response else { return };
            let Some(answer) = response.answers.as_ref().and_then(|a| a.first()) else {
                return;
            };
            let decision = match answer.selected.as_slice() {
                [choice] if choice == "Grant" => BudgetDecision::Grant {
                    extra: request.extra,
                },
                [choice] if choice == "Deny" => BudgetDecision::Deny {
                    reason: answer
                        .comments
                        .get("Deny")
                        .filter(|comment| !comment.trim().is_empty())
                        .cloned()
                        .unwrap_or_else(|| "Owner declined the extension".into()),
                },
                _ => return,
            };
            if let Err(error) = delivery
                .execute(
                    &request.coordinator,
                    BudgetAction::Decide {
                        worker: request.worker,
                        request_id: Some(request.id.clone()),
                        decision,
                    },
                )
                .await
            {
                crate::logging::warn(&format!(
                    "Could not apply budget decision {}: {error:#}",
                    request.id
                ));
            }
        });
    }
}

fn coordinator_available(member: &crate::server::SwarmMember) -> bool {
    !matches!(
        member.status.as_str(),
        "stopped" | "failed" | "offline" | "crashed"
    )
}

pub(in crate::server) fn resume(handles: &crate::server::ServerHandles) {
    let swarm = LiveTurnSwarmContext::new(
        &handles.swarm_state.members,
        &handles.swarm_state.swarms_by_id,
        &handles.event_history,
        &handles.event_counter,
        &handles.swarm_event_tx,
    );
    Delivery::new(
        &handles.sessions,
        swarm,
        &handles.soft_interrupt_queues,
        &handles.swarm_state.coordinators,
    )
    .resume_pending();
}
