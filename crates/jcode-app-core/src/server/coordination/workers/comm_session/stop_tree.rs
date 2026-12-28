use super::*;

/// Shared server state the stop-tree walk reads and clears.
#[derive(Clone, Copy)]
pub(in crate::server) struct StopTreeHandles<'a> {
    pub(in crate::server) sessions: &'a SessionAgents,
    pub(in crate::server) client_connections: &'a RwLock<HashMap<String, ClientConnectionInfo>>,
    pub(in crate::server) swarm_members: &'a Arc<RwLock<HashMap<String, SwarmMember>>>,
    pub(in crate::server) swarms_by_id: &'a Arc<RwLock<HashMap<String, HashSet<String>>>>,
    pub(in crate::server) swarm_coordinators: &'a Arc<RwLock<HashMap<String, String>>>,
    pub(in crate::server) swarm_plans: &'a Arc<RwLock<HashMap<String, VersionedPlan>>>,
    pub(in crate::server) channel_subscriptions: &'a ChannelSubscriptions,
    pub(in crate::server) channel_subscriptions_by_session: &'a ChannelSubscriptions,
    pub(in crate::server) event_history: &'a Arc<RwLock<std::collections::VecDeque<SwarmEvent>>>,
    pub(in crate::server) event_counter: &'a Arc<std::sync::atomic::AtomicU64>,
    pub(in crate::server) swarm_event_tx: &'a broadcast::Sender<SwarmEvent>,
    pub(in crate::server) soft_interrupt_queues: &'a SessionInterruptQueues,
    pub(in crate::server) await_members_runtime:
        &'a crate::server::await_members_state::AwaitMembersRuntime,
}

/// Stop a locally authorized subtree. Callers establish authority before
/// entering this path and must not acknowledge completion on an error.
pub(in crate::server) async fn stop_local_tree(
    target_session: String,
    reason: String,
    handles: &StopTreeHandles<'_>,
) -> anyhow::Result<Vec<String>> {
    stop_tree(target_session, reason, handles, true).await
}

/// Close a session through the same stop path, cancelling the running turn
/// without the closing-summary grace that `stop_local_tree` gives a stop.
pub(in crate::server) async fn close_local_session(
    target_session: String,
    reason: String,
    handles: &StopTreeHandles<'_>,
) -> anyhow::Result<Vec<String>> {
    stop_tree(target_session, reason, handles, false).await
}

async fn stop_tree(
    target_session: String,
    reason: String,
    handles: &StopTreeHandles<'_>,
    graceful_finish: bool,
) -> anyhow::Result<Vec<String>> {
    let StopTreeHandles {
        sessions,
        client_connections,
        swarm_members,
        swarms_by_id,
        swarm_coordinators,
        swarm_plans,
        channel_subscriptions,
        channel_subscriptions_by_session,
        event_history,
        event_counter,
        swarm_event_tx,
        soft_interrupt_queues,
        await_members_runtime,
    } = *handles;
    let mut durable_stops = Vec::new();
    let stop = async {
        let activity = crate::turn_activity::global();
        let cancel_turn = |session: &str| {
            crate::turn_cancel_registry::mark_interruption(
                session,
                crate::turn_cancel_registry::TurnInterruptionReason::Cancel,
            );
            crate::server::swarm::cancel_active_turns(session);
        };
        let mut pending = vec![target_session];
        let mut tree = HashMap::new();
        let mut finishing = false;
        while let Some(session) = pending.pop() {
            if tree.contains_key(&session) {
                continue;
            }
            let parent_lock = spawn_admission_lock(&format!("stop-tree:{session}"));
            let guard = {
                let _parent_guard = parent_lock.lock().await;
                let guard = activity.stop(&session)?;
                durable_stops.push(session.clone());
                pending.extend(
                    swarm_members
                        .read()
                        .await
                        .values()
                        .filter(|member| {
                            member.report_back_to_session_id.as_deref() == Some(&session)
                        })
                        .map(|member| member.session_id.clone()),
                );
                guard
            };
            if crate::tool::interactive::is_waiting_on_owner(&session) {
                cancel_turn(&session);
                crate::server::ask_chain::withdraw_worker(&session);
            } else if graceful_finish {
                finishing |= crate::turn_cancel_registry::request_finish(&session, &reason);
            }
            crate::server::reload_recovery::cancel(&session)?;
            tree.insert(session, guard);
        }
        let idle = || async {
            for session in tree.keys() {
                activity.wait_until_idle(session).await;
            }
        };
        if finishing {
            // The turn caps summary requests at two. A wall-clock deadline also
            // covers a tool or provider that never yields a safe boundary.
            if tokio::time::timeout(std::time::Duration::from_secs(30), idle())
                .await
                .is_err()
            {
                crate::logging::debug("Swarm stop grace expired, cancelling remaining turns");
            }
        }
        for session in tree.keys() {
            cancel_turn(session);
        }
        if tokio::time::timeout(std::time::Duration::from_secs(1), idle())
            .await
            .is_err()
        {
            for session in tree.keys() {
                crate::turn_cancel_registry::force_stop(session);
            }
            tokio::time::timeout(std::time::Duration::from_secs(4), idle())
                .await
                .map_err(|_| anyhow::anyhow!("Timed out waiting for stopped turns to finish"))?;
        }

        let background = crate::background::global();
        for task in background
            .list_recent(None, 0)
            .await
            .into_iter()
            .filter(|task| tree.contains_key(&task.session_id))
        {
            background.cancel(&task.task_id).await?;
        }

        let swarm_state = SwarmState {
            members: Arc::clone(swarm_members),
            swarms_by_id: Arc::clone(swarms_by_id),
            plans: Arc::clone(swarm_plans),
            coordinators: Arc::clone(swarm_coordinators),
        };
        let mut affected_swarms = HashSet::new();
        for session in tree.keys() {
            stop_cleanup::close_stopped_session(
                sessions,
                soft_interrupt_queues,
                client_connections,
                session,
            )
            .await?;

            crate::server::ask_chain::withdraw_worker(session);
            crate::server::comm_await::stop_session_awaits(await_members_runtime, session).await;
            {
                let members = swarm_members.read().await;
                if let Some(member) = members.get(session)
                    && let Some(swarm_id) = &member.swarm_id
                {
                    let unique_name = member.friendly_name.is_some()
                        && !members.values().any(|other| {
                            other.session_id != *session
                                && other.swarm_id == member.swarm_id
                                && other.friendly_name == member.friendly_name
                        });
                    crate::server::await_members_state::record_stopped_member(
                        swarm_id,
                        session,
                        member.friendly_name.clone(),
                        unique_name,
                    );
                    affected_swarms.insert(swarm_id.clone());
                }
            }
            update_member_status(
                session,
                "stopped",
                Some(reason.clone()),
                swarm_members,
                swarms_by_id,
                Some(event_history),
                Some(event_counter),
                Some(swarm_event_tx),
            )
            .await;
            fanout_session_event(
                swarm_members,
                session,
                ServerEvent::SessionCloseRequested {
                    reason: reason.clone(),
                },
            )
            .await;
            remove_session_channel_subscriptions(
                session,
                channel_subscriptions,
                channel_subscriptions_by_session,
            )
            .await;
        }
        for swarm_id in affected_swarms {
            persist_swarm_state_for(&swarm_id, &swarm_state).await;
        }
        let stopped_sessions: std::collections::HashSet<String> = tree.keys().cloned().collect();
        crate::server::harness_listener::federation::spawn::stop_coordinators_for_sessions(
            &stopped_sessions,
        )
        .await;
        Ok::<_, anyhow::Error>(())
    };
    let result = stop.await;
    if result.is_err() {
        for session in &durable_stops {
            jcode_base::request_usage::finish_worker(
                session,
                jcode_base::request_usage::TerminalState::Stopped,
                None,
            );
        }
    }
    result.map(|()| durable_stops)
}

pub(in crate::server) async fn stop_federated_seat(
    handles: &crate::server::ServerHandles,
    target: &str,
) -> anyhow::Result<Vec<String>> {
    stop_local_tree(
        target.to_owned(),
        "Stopped through the federation roster".to_owned(),
        &StopTreeHandles {
            sessions: &handles.sessions,
            client_connections: &handles.client_connections,
            swarm_members: &handles.swarm_state.members,
            swarms_by_id: &handles.swarm_state.swarms_by_id,
            swarm_coordinators: &handles.swarm_state.coordinators,
            swarm_plans: &handles.swarm_state.plans,
            channel_subscriptions: &handles.channel_subscriptions,
            channel_subscriptions_by_session: &handles.channel_subscriptions_by_session,
            event_history: &handles.event_history,
            event_counter: &handles.event_counter,
            swarm_event_tx: &handles.swarm_event_tx,
            soft_interrupt_queues: &handles.soft_interrupt_queues,
            await_members_runtime: &handles.await_members_runtime,
        },
    )
    .await
}
