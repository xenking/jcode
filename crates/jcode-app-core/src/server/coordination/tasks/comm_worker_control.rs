use super::comm_session::swarm_stop_target::{owns_worker, resolve_stop_target_session};
use super::{Agent, SessionAgents, SwarmMember, broadcast_swarm_status, fanout_session_event};
use crate::agent::worker_control;
use crate::protocol::{NotificationType, ServerEvent, SwarmWorkerControl};
use anyhow::{Result, ensure};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::{Mutex, OwnedMutexGuard, RwLock, mpsc};

#[derive(Clone)]
struct WorkerTarget {
    coordinator: String,
    worker: String,
    swarm: String,
    members: Arc<RwLock<HashMap<String, SwarmMember>>>,
    swarms: Arc<RwLock<HashMap<String, HashSet<String>>>>,
    sessions: SessionAgents,
}

impl WorkerTarget {
    async fn publish_pending(&self) {
        if let Some(member) = self.members.write().await.get_mut(&self.worker) {
            member.runtime.pending_model = worker_control::pending_model(&self.worker);
        }
        broadcast_swarm_status(&self.swarm, &self.members, &self.swarms).await;
    }

    async fn name(&self) -> Result<String> {
        let members = self.members.read().await;
        let target = members.get(&self.worker).filter(|target| {
            target.swarm_id.as_deref() == Some(&self.swarm)
                && members
                    .get(&self.coordinator)
                    .is_some_and(|coordinator| coordinator.swarm_id.as_deref() == Some(&self.swarm))
                && owns_worker(&members, &self.coordinator, target)
        });
        let target = target.ok_or_else(|| {
            anyhow::anyhow!(
                "Session '{}' is not an owned worker of this coordinator",
                self.worker
            )
        })?;
        ensure!(
            target.status != "stopped",
            "Worker '{}' is stopped",
            self.worker
        );
        Ok(target
            .task_label
            .clone()
            .or(target.friendly_name.clone())
            .unwrap_or_else(|| self.worker.clone()))
    }

    async fn coordinator_notice(&self, message: String) {
        coordinator_notice(&self.sessions, &self.members, &self.coordinator, message).await;
    }

    async fn apply(
        &self,
        mut agent: OwnedMutexGuard<Agent>,
        control: SwarmWorkerControl,
    ) -> Result<String> {
        let _admission = crate::turn_activity::global().admit(&self.worker)?;
        ensure!(
            agent.session_id() == self.worker
                && self
                    .sessions
                    .snapshot()
                    .await
                    .get(&self.worker)
                    .is_some_and(|live| Arc::ptr_eq(live, OwnedMutexGuard::mutex(&agent))),
            "Worker runtime changed before the request could apply"
        );
        // Re-check after waiting: the worker could have left or been stopped.
        let name = self.name().await?;
        match control {
            SwarmWorkerControl::SetModel { model, effort } => {
                if !agent.apply_worker_model(&model, effort.as_deref())? {
                    return Ok(format!("{name}: already using {model}; no model change"));
                }
                let model = agent.provider_model();
                let provider = agent.provider_name();
                let effort = agent.provider_reasoning_effort();
                let resolved_credential = agent.active_resolved_credential();
                if let Some(member) = self.members.write().await.get_mut(&self.worker) {
                    member.runtime.model = Some(model.clone());
                    member.runtime.provider = Some(provider.clone());
                    member.runtime.effort = effort.clone();
                    member.runtime.auth_method =
                        resolved_credential.map(|auth| auth.auth_method_label().to_string());
                }
                fanout_session_event(
                    &self.members,
                    &self.worker,
                    agent.worker_model_changed_event(),
                )
                .await;
                let detail = match effort {
                    Some(effort) => format!("{model} · {effort}"),
                    None => model,
                };
                broadcast_swarm_status(&self.swarm, &self.members, &self.swarms).await;
                let worker_notice = format!("Worker model set to {detail}");
                agent.record_swarm_worker_notice(&worker_notice);
                notice(&self.members, &self.worker, worker_notice).await;
                let message = format!("{name}: model set to {detail}");
                self.coordinator_notice(message.clone()).await;
                Ok(message)
            }
            SwarmWorkerControl::Compact => {
                agent.mark_swarm_worker()?;
                let (message, started) = agent.request_manual_compaction();
                ensure!(started, "{message}");
                fanout_session_event(
                    &self.members,
                    &self.worker,
                    ServerEvent::CompactionStarted {
                        trigger: "manual".into(),
                        pre_tokens: 0,
                    },
                )
                .await;
                let message = format!("{name}: context compaction started");
                self.coordinator_notice(message.clone()).await;
                Ok(message)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle(
    id: u64,
    coordinator: String,
    target: String,
    control: SwarmWorkerControl,
    client: &mpsc::UnboundedSender<ServerEvent>,
    sessions: &SessionAgents,
    members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    swarms: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
) {
    let result: Result<_> = async {
        let swarm = members
            .read()
            .await
            .get(&coordinator)
            .and_then(|member| member.swarm_id.clone())
            .ok_or_else(|| anyhow::anyhow!("Not in a swarm"))?;
        let worker = resolve_stop_target_session(&swarm, &target, members)
            .await
            .map_err(anyhow::Error::msg)?;
        let target = WorkerTarget {
            coordinator,
            worker,
            swarm,
            members: Arc::clone(members),
            swarms: Arc::clone(swarms),
            sessions: Arc::clone(sessions),
        };
        let name = target.name().await?;
        if let SwarmWorkerControl::SetModel { model, .. } = &control {
            worker_control::validate_model(model)?;
        }
        let agent = super::worker_revive::live_or_revived_agent(&target.worker, sessions)
            .await
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Worker '{}' has no available runtime (it may be stopped)",
                    target.worker
                )
            })?;
        let compact = matches!(control, SwarmWorkerControl::Compact);
        if let Ok(guard) = Arc::clone(&agent).try_lock_owned()
            && !guard.is_compacting_now()
        {
            worker_control::discard(&target.worker, &control)?;
            let message = target.apply(guard, control).await?;
            if compact {
                monitor_compaction(target.clone(), agent, name);
            }
            target.publish_pending().await;
            return Ok((target.worker, false, message));
        }
        let current = if let SwarmWorkerControl::SetModel {
            model,
            effort: None,
        } = &control
        {
            super::SessionControlHandle::provider_for_session(&target.worker)
                .filter(|provider| worker_control::current_model(provider.as_ref(), model))
                .map(|_| model.clone())
        } else {
            None
        };
        let (pending, message) = if let Some(model) = current {
            worker_control::discard(&target.worker, &control)?;
            (
                false,
                format!("{name}: already using {model}; no model change"),
            )
        } else {
            worker_control::schedule(&target.worker, &target.coordinator, control)?;
            let action = if compact {
                "compaction"
            } else {
                "model change"
            };
            (
                true,
                format!("{name}: {action} scheduled at the next provider request"),
            )
        };
        target.publish_pending().await;
        Ok((target.worker, pending, message))
    }
    .await;
    let _ = client.send(match result {
        Ok((target_session, scheduled, message)) => ServerEvent::CommWorkerControlResponse {
            id,
            target_session,
            scheduled,
            message,
        },
        Err(error) => ServerEvent::Error {
            id,
            message: error.to_string(),
            retry_after_secs: None,
        },
    });
}

pub(super) async fn report_scheduled_failure(
    sessions: &SessionAgents,
    members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    requester: &str,
    worker: &str,
    message: &str,
) {
    let name = members
        .read()
        .await
        .get(worker)
        .and_then(|member| member.task_label.clone().or(member.friendly_name.clone()));
    coordinator_notice(
        sessions,
        members,
        requester,
        format!(
            "{}: worker control failed: {message}",
            name.as_deref().unwrap_or(worker)
        ),
    )
    .await;
}

async fn coordinator_notice(
    sessions: &SessionAgents,
    members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    requester: &str,
    message: String,
) {
    if let Some(owner) = sessions.get(requester).await {
        let id = requester.to_owned();
        let message = message.clone();
        crate::runtime_activity::spawn(async move {
            let mut owner = owner.lock().await;
            if owner.session_id() == id {
                owner.record_swarm_worker_notice(&message);
            }
        });
    }
    notice(members, requester, message).await;
}

async fn notice(
    members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    session_id: &str,
    message: String,
) {
    fanout_session_event(
        members,
        session_id,
        ServerEvent::Notification {
            from_session: "jcode".into(),
            from_name: Some("Jcode".into()),
            notification_type: NotificationType::Message {
                scope: Some("swarm_worker_control".into()),
                channel: None,
                tldr: None,
            },
            message,
        },
    )
    .await;
}

fn monitor_compaction(target: WorkerTarget, agent: Arc<Mutex<Agent>>, name: String) {
    crate::runtime_activity::spawn(async move {
        if let Some(event) = super::worker_compaction::poll_agent_compaction_completion(agent).await
        {
            let summary = match &event {
                ServerEvent::CompactResult { .. } => "context compaction failed",
                _ => "context compacted",
            };
            super::publish_compaction_completion(crate::bus::Bus::global(), &target.worker, event);
            target
                .coordinator_notice(format!("{name}: {summary}"))
                .await;
        }
    });
}
