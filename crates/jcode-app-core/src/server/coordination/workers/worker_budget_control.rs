use crate::protocol::ServerEvent;
use crate::server::live_turn::{
    LiveTurnSwarmContext, QueuedWake, accept_live_wake, queue_wake_with_follow_up, wake_input,
};
use crate::server::{SessionAgents, SessionInterruptQueues, SwarmEvent, SwarmEventType};
use anyhow::{Context, Result};
use jcode_agent_runtime::SoftInterruptSource;
use jcode_base::worker_budget::{self, BudgetPhase, PendingBudget};
use jcode_session_types::budget::{BudgetAction, BudgetDecision, BudgetRequest, BudgetWake};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::{Notify, RwLock, broadcast, mpsc};
use tokio_util::sync::CancellationToken;

#[path = "worker_budget_control/card.rs"]
mod card;
use card::close_card;

static PENDING_CHANGED: Notify = Notify::const_new();
const TIMEOUT_REASON: &str = "Budget request timed out. Report what is done and what remains.";

#[derive(Clone)]
pub(in crate::server) struct Delivery {
    sessions: SessionAgents,
    swarm: LiveTurnSwarmContext,
    interrupts: SessionInterruptQueues,
    roots: Arc<RwLock<HashMap<String, String>>>,
}

pub(in crate::server) fn owner_command(session: &str, args: &[String]) -> Result<(Value, String)> {
    let (meter, message) = match args {
        [] => (
            worker_budget::worker_budget_meter(session)?,
            "Worker budget",
        ),
        [action, amounts @ ..] if action == "extend" => {
            let (meter, resolved) =
                worker_budget::extend_worker_budget(session, owner_extra(amounts)?)?;
            if let Some(request) = resolved {
                close_card(&request, "Budget extended by the owner");
                PENDING_CHANGED.notify_one();
            }
            (Some(meter), "Worker budget extended")
        }
        _ => anyhow::bail!(
            "expected worker_budget with no arguments or extend with positive amounts"
        ),
    };
    let budget = meter.map(|meter| {
        json!({
            "tool_calls": {"used": meter.usage.tool_calls, "limit": meter.tool_call_limit},
            "runtime_secs": {"used": meter.usage.runtime_secs, "limit": meter.runtime_secs_limit},
            "requests": {"used": meter.usage.requests, "limit": meter.request_limit}
        })
    });
    Ok((json!({"budget": budget}), message.into()))
}

fn owner_extra(amounts: &[String]) -> Result<jcode_session_types::budget::BudgetDelta> {
    let mut extra = jcode_session_types::budget::BudgetDelta::default();
    for amount in amounts {
        let (key, value) = amount
            .split_once('=')
            .context("expected budget dimension=amount")?;
        let value: u64 = value
            .parse()
            .context("expected a positive integer amount")?;
        anyhow::ensure!(value > 0, "expected a positive integer amount");
        match key {
            "tool_calls" if extra.tool_calls == 0 => extra.tool_calls = value,
            "runtime_secs" if extra.runtime_secs == 0 => extra.runtime_secs = value,
            "requests" if extra.requests == 0 => extra.requests = u32::try_from(value)?,
            _ => anyhow::bail!("unknown or repeated budget dimension"),
        }
    }
    Ok(extra)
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

    pub(in crate::server) fn start(
        self,
        mut events: broadcast::Receiver<SwarmEvent>,
        stop: CancellationToken,
    ) {
        tokio::spawn(async move {
            let mut restore = true;
            loop {
                let retry = self.deliver_limits().await.unwrap_or_else(|error| {
                    crate::logging::warn(&format!("Worker limit notification failed: {error:#}"));
                    true
                });
                let mut next = self.reconcile(restore).await;
                if retry {
                    let deadline = now() + 15;
                    next = Some(next.unwrap_or(deadline).min(deadline));
                }
                restore = false;
                let timer = async {
                    match next {
                        Some(at) => {
                            let delay = at.saturating_sub(now()).max(0).unsigned_abs();
                            tokio::time::sleep(Duration::from_secs(delay)).await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::pin!(timer);
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => return,
                        _ = PENDING_CHANGED.notified() => break,
                        _ = worker_budget::exhaustion::limit_reached() => break,
                        _ = &mut timer => break,
                        event = events.recv() => match event {
                            Ok(event) if coordinator_lost(&event.event) => break,
                            Ok(_) => {},
                            Err(broadcast::error::RecvError::Lagged(_)) => break,
                            Err(broadcast::error::RecvError::Closed) => return,
                        }
                    }
                }
            }
        });
    }

    pub(in crate::server) async fn deliver_limits(&self) -> Result<bool> {
        use worker_budget::exhaustion::{acknowledge_hit, pending_limit_hits};
        let mut retry = false;
        for (worker, hit) in pending_limit_hits()? {
            let Some(parent) = self.parent(&worker).await else {
                continue;
            };
            if !self.available(&parent).await {
                retry = true;
                continue;
            }
            let content = format!(
                "Worker {worker} reached its limit: {} {}/{}. Check its progress before deciding whether to continue. This is a notification, not an extension request.",
                hit.resource, hit.used, hit.limit
            );
            match self.wake_text(&parent, content, &hit.id, true).await {
                Ok(true) => acknowledge_hit(&worker, &hit)?,
                Ok(false) => retry = true,
                Err(error) => {
                    crate::logging::warn(&format!(
                        "Cannot notify {parent} about {worker}: {error:#}"
                    ));
                    retry = true;
                }
            }
        }
        Ok(retry)
    }

    async fn reconcile(&self, restore: bool) -> Option<i64> {
        let pending = match worker_budget::pending_requests() {
            Ok(pending) => pending,
            Err(error) => {
                crate::logging::warn(&format!(
                    "Could not load pending budget requests: {error:#}"
                ));
                return Some(now() + 5);
            }
        };
        let mut next = None;
        for request in pending {
            let deadline = match self.reconcile_request(&request, restore).await {
                Ok(deadline) => deadline,
                Err(error) => {
                    crate::logging::warn(&format!(
                        "Could not reconcile budget request {}: {error:#}",
                        request.request.id
                    ));
                    Some(now() + 1)
                }
            };
            if let Some(at) = deadline {
                next = Some(next.map_or(at, |previous: i64| previous.min(at)));
            }
        }
        next
    }

    async fn reconcile_request(
        &self,
        pending: &PendingBudget,
        restore: bool,
    ) -> Result<Option<i64>> {
        use BudgetPhase::{Escalated, Reminded, Requested};

        let config = crate::config::config().worker_budget();
        let deadline = pending.deadline(config);
        let request = &pending.request;
        let lost = pending.phase() != Escalated && !self.available(&request.coordinator).await;
        let (phase, reassign) = match pending.phase() {
            Requested | Reminded if lost => (Escalated, self.root_route(request).await),
            _ if deadline > now() => {
                if restore {
                    self.announce(pending, true).await;
                }
                return Ok(Some(deadline));
            }
            Requested => (Reminded, None),
            Reminded => (Escalated, self.root_route(request).await),
            Escalated => {
                self.resolve(
                    &request.worker,
                    &request.coordinator,
                    &request.id,
                    &BudgetDecision::Deny {
                        reason: TIMEOUT_REASON.into(),
                    },
                    false,
                )
                .await?;
                return Ok(None);
            }
        };
        let reassigned = reassign.is_some();
        let Some(updated) = worker_budget::advance_notice(pending, phase, reassign)? else {
            // A replacement or decision won the transaction. Refresh the schedule.
            return Ok(Some(now()));
        };
        if reassigned {
            close_card(request, "Budget request moved to the root coordinator");
        }
        if phase == Reminded || reassigned || restore {
            self.announce(&updated, reassigned || restore).await;
        } else if card::provider_only(request) {
            // Escalation to the same coordinator has no new wake. Show the
            // deferred owner card without repeating tool or runtime offers.
            self.offer_card(&updated);
        }
        Ok(Some(updated.deadline(config)))
    }

    async fn execute(&self, session: &str, action: BudgetAction) -> Result<Value> {
        match action {
            BudgetAction::Request {
                extra,
                reason,
                remaining_work,
            } => {
                if let Some(seat) =
                    crate::server::harness_listener::federation::spawn::hosted_seat_for_session(
                        session,
                    )
                {
                    let home = crate::storage::jcode_dir()?;
                    let request =
                        crate::server::harness_listener::federation::budget::submit_worker_request(
                            &home,
                            seat.attempt.seat,
                            session,
                            &seat.address,
                            seat.coordinator.as_str(),
                            seat.coordinator_daemon,
                            extra,
                            reason,
                            remaining_work,
                        )?;
                    return Ok(
                        json!({"status": "pending", "request": request, "next": "End this turn without abandoning the task. You will be woken with a grant or denial."}),
                    );
                }
                let submitted = worker_budget::submit(BudgetRequest {
                    id: crate::id::new_id("budget"),
                    worker: session.to_owned(),
                    coordinator: self.coordinator(session).await?,
                    extra,
                    reason,
                    remaining_work,
                })?;
                if let Some(previous) = submitted.replaced {
                    close_card(&previous, "Worker replaced this budget request");
                }
                if submitted.notify {
                    self.announce(&submitted.pending, true).await;
                    PENDING_CHANGED.notify_one();
                }
                Ok(
                    json!({"status": "pending", "request": submitted.pending.request, "next": "End this turn without abandoning the task. You will be woken with a grant or denial."}),
                )
            }
            BudgetAction::Decide {
                worker,
                request_id,
                decision,
            } => {
                let home = crate::storage::jcode_dir()?;
                if let Some(reply) =
                    crate::server::harness_listener::federation::budget::decide_remote(
                        &home,
                        &worker,
                        session,
                        &request_id,
                        &decision,
                    )?
                {
                    return Ok(reply);
                }
                self.resolve(&worker, session, &request_id, &decision, false)
                    .await
            }
        }
    }

    async fn announce(&self, pending: &PendingBudget, offer_card: bool) {
        let request = &pending.request;
        match worker_budget::is_pending(request) {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                crate::logging::warn(&format!(
                    "Could not check budget request {}: {error:#}",
                    request.id
                ));
                return;
            }
        }
        if offer_card {
            self.offer_card(pending);
        }
        let payload = BudgetWake::BudgetRequest {
            request,
            meter: pending.meter,
        };
        let (suffix, prefix) = match pending.phase() {
            BudgetPhase::Requested => ("", ""),
            BudgetPhase::Reminded => ("-reminder", "Reminder. "),
            BudgetPhase::Escalated => ("-escalated", "Escalated to the root coordinator. "),
        };
        let guidance = format!(
            "{prefix}Weigh progress so far, the work remaining, and the amount requested. Resolve with swarm grant_budget and an amount, or deny_budget and a reason. Use to_session and request_id from this request. Keep the worker's existing session."
        );
        self.deliver(
            &request.coordinator,
            payload,
            &guidance,
            &format!("{}{suffix}", request.id),
            true,
        )
        .await;
    }

    async fn available(&self, session: &str) -> bool {
        !crate::turn_activity::session_is_stopped(session)
            && self
                .swarm
                .members
                .read()
                .await
                .get(session)
                .is_some_and(|member| !unavailable(&member.status))
    }

    async fn parent(&self, worker: &str) -> Option<String> {
        let live_parent = self
            .swarm
            .members
            .read()
            .await
            .get(worker)
            .and_then(|member| member.report_back_to_session_id.clone());
        // A reopened worker can be attached before its live swarm membership
        // has recovered. Use the parent written at spawn, not a caller target.
        live_parent
            .or_else(|| {
                let saved = match crate::session::Session::load_startup_stub(worker) {
                    Ok(saved) => saved,
                    Err(_) => return None,
                };
                if !saved.is_swarm_worker() {
                    return None;
                }
                saved.parent_id().map(str::to_owned)
            })
            .filter(|parent| parent != worker)
    }

    async fn coordinator(&self, worker: &str) -> Result<String> {
        let parent = self
            .parent(worker)
            .await
            .context("only a spawned worker can request budget")?;
        if self.available(&parent).await {
            Ok(parent)
        } else {
            self.root(worker)
                .await
                .filter(|root| root != worker)
                .context("no coordinator for budget request; the owner can extend this worker's budget in Desktop")
        }
    }

    async fn root(&self, worker: &str) -> Option<String> {
        let (swarm_id, ancestor) = {
            let members = self.swarm.members.read().await;
            let swarm_id = members.get(worker)?.swarm_id.clone();
            let ancestor = crate::server::swarm_ancestry::swarm_ancestors(&members, worker).pop();
            (swarm_id, ancestor)
        };
        match swarm_id {
            Some(id) => self.roots.read().await.get(&id).cloned().or(ancestor),
            None => ancestor,
        }
    }

    async fn root_route(&self, request: &BudgetRequest) -> Option<(String, String)> {
        self.root(&request.worker)
            .await
            .filter(|root| *root != request.coordinator && *root != request.worker)
            .map(|root| (crate::id::new_id("budget"), root))
    }

    async fn resolve(
        &self,
        worker: &str,
        coordinator: &str,
        id: &str,
        decision: &BudgetDecision,
        owner: bool,
    ) -> Result<Value> {
        let request = worker_budget::decide(worker, coordinator, id, decision)?;
        let woke = self.publish_decision(&request, decision, owner).await;
        Ok(
            json!({"request_id": request.id, "worker": worker, "outcome": decision, "wake_delivered": woke}),
        )
    }

    pub(in crate::server) async fn owner_grant_settled(&self, request: &BudgetRequest) {
        let decision = BudgetDecision::Grant {
            extra: request.extra,
        };
        self.publish_decision(request, &decision, true).await;
    }

    async fn publish_decision(
        &self,
        request: &BudgetRequest,
        decision: &BudgetDecision,
        owner: bool,
    ) -> bool {
        close_card(
            request,
            match decision {
                BudgetDecision::Grant { .. } => "Budget extension granted",
                BudgetDecision::Deny { reason } => reason,
            },
        );
        PENDING_CHANGED.notify_one();
        let wake = || BudgetWake::BudgetDecision {
            request,
            outcome: decision,
        };
        let woke = self.deliver(&request.worker, wake(), "Continue the same task if granted. If denied, wrap up and report what is done and what remains.", &format!("{}-decision", request.id), false).await;
        if owner {
            self.deliver(
                &request.coordinator,
                wake(),
                "The owner already resolved this request. Do not decide it again.",
                &format!("{}-owner", request.id),
                false,
            )
            .await;
        }
        woke
    }

    async fn deliver(
        &self,
        target: &str,
        wake: BudgetWake<'_>,
        guidance: &str,
        id: &str,
        urgent: bool,
    ) -> bool {
        match self.wake(target, wake, guidance, id, urgent).await {
            Ok(delivered) => delivered,
            Err(error) => {
                crate::logging::warn(&format!("Could not deliver budget wake {id}: {error:#}"));
                false
            }
        }
    }

    async fn wake(
        &self,
        target: &str,
        payload: BudgetWake<'_>,
        guidance: &str,
        id: &str,
        urgent: bool,
    ) -> Result<bool> {
        let content = format!("{}\n{guidance}", serde_json::to_string(&payload)?);
        self.wake_text(target, content, id, urgent).await
    }

    async fn wake_text(
        &self,
        target: &str,
        content: String,
        id: &str,
        urgent: bool,
    ) -> Result<bool> {
        if accept_live_wake(
            target,
            &content,
            None,
            &self.sessions,
            self.swarm.clone(),
            Some(id.to_owned()),
            false,
        )
        .await?
        {
            return Ok(true);
        }
        // The target's turn is running or closing. Queue the wake for its next
        // safe point, and start its own turn if no safe point is left.
        Ok(queue_wake_with_follow_up(
            target,
            QueuedWake {
                input: wake_input(&content, None),
                source: SoftInterruptSource::System,
                urgent,
                delivery_id: id.to_owned(),
            },
            &self.interrupts,
            &self.sessions,
            self.swarm.clone(),
        )
        .await)
    }

    pub(in crate::server) async fn wake_budget_target(
        &self,
        target: &str,
        content: String,
        id: &str,
        urgent: bool,
        driven: bool,
    ) -> bool {
        if driven {
            match crate::server::live_turn::accept_driven_wake(
                target,
                &content,
                &self.sessions,
                self.swarm.clone(),
                Some(id.to_owned()),
            )
            .await
            {
                Ok(true) => return true,
                Ok(false) => {
                    // Loaded but busy: fall through to the same soft-interrupt
                    // queue delivery uses. A stopped session must not queue.
                    if crate::turn_activity::session_is_stopped(target) {
                        return false;
                    }
                }
                Err(error) => {
                    crate::logging::warn(&format!("Could not deliver budget wake {id}: {error:#}"));
                    return false;
                }
            }
        }
        match self.wake_text(target, content, id, urgent).await {
            Ok(delivered) => delivered,
            Err(error) => {
                crate::logging::warn(&format!("Could not deliver budget wake {id}: {error:#}"));
                false
            }
        }
    }
}

/// Wake a local session through the same live-wake path a local budget item
/// uses. Used by the federation extension loops for the coordinator on R and
/// the worker on W.
pub(in crate::server) async fn wake_budget_target(
    handles: &crate::server::ServerHandles,
    target: &str,
    content: String,
    id: &str,
    urgent: bool,
    driven: bool,
) -> bool {
    let swarm = LiveTurnSwarmContext::new(
        &handles.swarm_state.members,
        &handles.swarm_state.swarms_by_id,
        &handles.event_history,
        &handles.event_counter,
        &handles.swarm_event_tx,
    );
    let delivery = Delivery::new(
        &handles.sessions,
        swarm,
        &handles.soft_interrupt_queues,
        &handles.swarm_state.coordinators,
    );
    delivery
        .wake_budget_target(target, content, id, urgent, driven)
        .await
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn unavailable(status: &str) -> bool {
    matches!(status, "stopped" | "failed" | "offline" | "crashed")
}

fn coordinator_lost(event: &SwarmEventType) -> bool {
    match event {
        SwarmEventType::StatusChange {
            old_status,
            new_status,
        } => !unavailable(old_status) && unavailable(new_status),
        SwarmEventType::MemberChange { action } => action == "left",
        _ => false,
    }
}

pub(in crate::server) fn start(handles: &crate::server::ServerHandles, stop: CancellationToken) {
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
    .start(handles.swarm_event_tx.subscribe(), stop);
}
