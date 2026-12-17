use super::*;

/// Stop a locally authorized subtree. Callers establish authority before
/// entering this path and must not acknowledge completion on an error.
pub(super) async fn stop_local_tree(
    target_session: String,
    reason: String,
    sessions: &SessionAgents,
    client_connections: &RwLock<HashMap<String, ClientConnectionInfo>>,
    swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    swarms_by_id: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    swarm_coordinators: &Arc<RwLock<HashMap<String, String>>>,
    swarm_plans: &Arc<RwLock<HashMap<String, VersionedPlan>>>,
    channel_subscriptions: &ChannelSubscriptions,
    channel_subscriptions_by_session: &ChannelSubscriptions,
    event_history: &Arc<RwLock<std::collections::VecDeque<SwarmEvent>>>,
    event_counter: &Arc<std::sync::atomic::AtomicU64>,
    swarm_event_tx: &broadcast::Sender<SwarmEvent>,
    soft_interrupt_queues: &SessionInterruptQueues,
    await_members_runtime: &crate::server::await_members_state::AwaitMembersRuntime,
) -> anyhow::Result<Vec<String>> {
    let mut durable_stops = Vec::new();
    let stop = async {
        let activity = crate::turn_activity::global();
        let mut pending = vec![target_session];
        let mut tree = HashMap::new();
        let mut finishing = false;
        while let Some(session) = pending.pop() {
            if tree.contains_key(&session) {
                continue;
            }
            // A concurrent spawn either registered its child before this read,
            // or observes the stop marker at its own admission boundary.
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
            finishing |= crate::turn_cancel_registry::request_finish(&session, &reason);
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
            crate::turn_cancel_registry::mark_interruption(
                session,
                crate::turn_cancel_registry::TurnInterruptionReason::Cancel,
            );
            crate::server::swarm::cancel_active_turns(session);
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
        &handles.sessions,
        &handles.client_connections,
        &handles.swarm_state.members,
        &handles.swarm_state.swarms_by_id,
        &handles.swarm_state.coordinators,
        &handles.swarm_state.plans,
        &handles.channel_subscriptions,
        &handles.channel_subscriptions_by_session,
        &handles.event_history,
        &handles.event_counter,
        &handles.swarm_event_tx,
        &handles.soft_interrupt_queues,
        &handles.await_members_runtime,
    )
    .await
}
