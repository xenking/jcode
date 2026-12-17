//! Swarm membership bookkeeping when a resumed session replaces its temporary one.

use super::*;

pub(super) struct ResumeMembership<'a> {
    pub(super) old_session_id: &'a str,
    pub(super) session_id: &'a str,
    pub(super) swarm_members: &'a Arc<RwLock<HashMap<String, SwarmMember>>>,
    pub(super) swarms_by_id: &'a Arc<RwLock<HashMap<String, HashSet<String>>>>,
    pub(super) swarm_plans: &'a Arc<RwLock<HashMap<String, VersionedPlan>>>,
    pub(super) swarm_coordinators: &'a Arc<RwLock<HashMap<String, String>>>,
    pub(super) file_touch: &'a FileTouchService,
    pub(super) channel_subscriptions: &'a ChannelSubscriptions,
    pub(super) channel_subscriptions_by_session: &'a ChannelSubscriptions,
    pub(super) event_history: &'a Arc<RwLock<std::collections::VecDeque<SwarmEvent>>>,
    pub(super) event_counter: &'a Arc<std::sync::atomic::AtomicU64>,
    pub(super) swarm_event_tx: &'a broadcast::Sender<SwarmEvent>,
}

pub(super) async fn bookkeep_resume_membership(
    membership: &ResumeMembership<'_>,
    lap: &mut impl FnMut(&'static str),
) {
    let old_session_id = membership.old_session_id.to_string();
    let session_id = membership.session_id.to_string();
    let swarm_members = membership.swarm_members;
    let swarms_by_id = membership.swarms_by_id;
    let swarm_plans = membership.swarm_plans;
    let swarm_coordinators = membership.swarm_coordinators;
    let file_touch = membership.file_touch;
    let channel_subscriptions = membership.channel_subscriptions;
    let channel_subscriptions_by_session = membership.channel_subscriptions_by_session;
    let event_history = membership.event_history;
    let event_counter = membership.event_counter;
    let swarm_event_tx = membership.swarm_event_tx;

    let old_friendly_name = {
        let members = swarm_members.read().await;
        members
            .get(&old_session_id)
            .and_then(|member| member.friendly_name.clone())
    };
    let rename =
        rename_swarm_member_session(&old_session_id, &session_id, swarm_members, swarms_by_id)
            .await;
    lap("swarm_rename");
    remove_session_channel_subscriptions(
        &old_session_id,
        channel_subscriptions,
        channel_subscriptions_by_session,
    )
    .await;
    file_touch.clear_session(&old_session_id).await;
    let abandoned_swarm_id = rename
        .old_swarm_id
        .clone()
        .filter(|old| rename.new_swarm_id.as_ref() != Some(old));
    {
        let mut coordinators = swarm_coordinators.write().await;
        // The temporary connection's own swarm is abandoned on resume.
        // Renaming its coordinator entry would make the resumed session
        // coordinate a swarm it never joined (issue #1650).
        if let Some(abandoned) = abandoned_swarm_id.as_ref()
            && coordinators.get(abandoned) == Some(&old_session_id)
        {
            coordinators.remove(abandoned);
        }
        for coordinator in coordinators.values_mut() {
            if *coordinator == old_session_id {
                *coordinator = session_id.clone();
            }
        }
    }
    if let Some(healed) = rename.healed_swarm_id.as_ref() {
        remove_plan_participant(healed, &session_id, swarm_plans).await;
        let mut coordinators = swarm_coordinators.write().await;
        if coordinators.get(healed) == Some(&session_id) {
            coordinators.remove(healed);
        }
    }
    if let Some(abandoned) = abandoned_swarm_id.as_ref() {
        remove_plan_participant(abandoned, &old_session_id, swarm_plans).await;
    }
    for stale_swarm_id in abandoned_swarm_id
        .iter()
        .chain(rename.healed_swarm_id.iter())
        .filter(|stale| rename.new_swarm_id.as_ref() != Some(*stale))
    {
        let swarm_state = SwarmState {
            members: Arc::clone(swarm_members),
            swarms_by_id: Arc::clone(swarms_by_id),
            plans: Arc::clone(swarm_plans),
            coordinators: Arc::clone(swarm_coordinators),
        };
        persist_swarm_state_for(stale_swarm_id, &swarm_state).await;
        broadcast_swarm_status(stale_swarm_id, swarm_members, swarms_by_id).await;
    }
    lap("swarm_cleanup");
    let resumed_swarm_id = {
        let members = swarm_members.read().await;
        members
            .get(&session_id)
            .and_then(|member| member.swarm_id.clone())
    };
    if let Some(swarm_id) = resumed_swarm_id {
        rename_plan_participant(&swarm_id, &old_session_id, &session_id, swarm_plans).await;
        reclaim_coordinator_slot_on_resume(
            &swarm_id,
            &session_id,
            swarm_members,
            swarm_coordinators,
        )
        .await;
        let swarm_state = SwarmState {
            members: Arc::clone(swarm_members),
            swarms_by_id: Arc::clone(swarms_by_id),
            plans: Arc::clone(swarm_plans),
            coordinators: Arc::clone(swarm_coordinators),
        };
        persist_swarm_state_for(&swarm_id, &swarm_state).await;
    }
    if old_session_id != session_id {
        let joined_friendly_name = {
            let members = swarm_members.read().await;
            members
                .get(&session_id)
                .and_then(|member| member.friendly_name.clone())
        };
        if let Some(old_swarm_id) = rename.old_swarm_id.as_ref() {
            super::super::record_swarm_event(
                event_history,
                event_counter,
                swarm_event_tx,
                old_session_id.clone(),
                old_friendly_name,
                Some(old_swarm_id.clone()),
                crate::server::SwarmEventType::MemberChange {
                    action: "left".into(),
                },
            )
            .await;
        }
        if let Some(healed) = rename.healed_swarm_id.as_ref() {
            super::super::record_swarm_event(
                event_history,
                event_counter,
                swarm_event_tx,
                session_id.clone(),
                joined_friendly_name.clone(),
                Some(healed.clone()),
                crate::server::SwarmEventType::MemberChange {
                    action: "left".into(),
                },
            )
            .await;
        }
        if let Some(new_swarm_id) = rename.new_swarm_id.as_ref() {
            super::super::record_swarm_event(
                event_history,
                event_counter,
                swarm_event_tx,
                session_id.clone(),
                joined_friendly_name,
                Some(new_swarm_id.clone()),
                crate::server::SwarmEventType::MemberChange {
                    action: "joined".into(),
                },
            )
            .await;
        }
    }
    lap("swarm_persist");
}
