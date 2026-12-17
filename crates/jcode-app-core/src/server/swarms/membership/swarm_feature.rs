use std::{
    collections::VecDeque,
    sync::{Arc, atomic::AtomicU64},
};

use tokio::sync::{RwLock, broadcast, mpsc};

use crate::protocol::ServerEvent;
use crate::server::{
    ChannelSubscriptions, SwarmEvent, SwarmEventType, SwarmState, broadcast_swarm_status,
    persist_swarm_state_for, record_swarm_event, remove_session_channel_subscriptions,
    remove_session_from_swarm, swarm_id_for_session,
};

#[cfg(test)]
#[path = "swarm_feature_tests.rs"]
mod tests;

pub(in crate::server) struct SwarmFeature<'a> {
    state: SwarmState,
    channels: &'a ChannelSubscriptions,
    channels_by_session: &'a ChannelSubscriptions,
    history: &'a Arc<RwLock<VecDeque<SwarmEvent>>>,
    counter: &'a Arc<AtomicU64>,
    events: &'a broadcast::Sender<SwarmEvent>,
}

impl<'a> SwarmFeature<'a> {
    pub(in crate::server) fn new(
        state: SwarmState,
        channels: &'a ChannelSubscriptions,
        channels_by_session: &'a ChannelSubscriptions,
        history: &'a Arc<RwLock<VecDeque<SwarmEvent>>>,
        counter: &'a Arc<AtomicU64>,
        events: &'a broadcast::Sender<SwarmEvent>,
    ) -> Self {
        Self {
            state,
            channels,
            channels_by_session,
            history,
            counter,
            events,
        }
    }

    pub(in crate::server) async fn apply(
        &self,
        request: u64,
        session: &str,
        enabled: bool,
        current: &mut bool,
        reply: &mpsc::UnboundedSender<ServerEvent>,
    ) {
        if *current != enabled {
            *current = enabled;
            self.leave(session, enabled).await;
            if !enabled || !self.join(session).await {
                let _client_disconnected = reply.send(ServerEvent::SwarmStatus {
                    members: Vec::new(),
                });
            }
        }
        let _client_disconnected = reply.send(ServerEvent::Done { id: request });
    }

    async fn leave(&self, session: &str, enabled: bool) {
        let departed = {
            let mut members = self.state.members.write().await;
            let Some(member) = members.get_mut(session) else {
                return;
            };
            member.swarm_enabled = enabled;
            member.role = "agent".into();
            member
                .swarm_id
                .take()
                .map(|swarm| (swarm, member.friendly_name.clone()))
        };
        if let Some((swarm, name)) = departed {
            remove_session_from_swarm(
                session,
                &swarm,
                &self.state.members,
                &self.state.swarms_by_id,
                &self.state.coordinators,
                &self.state.plans,
            )
            .await;
            remove_session_channel_subscriptions(session, self.channels, self.channels_by_session)
                .await;
            self.publish(session, swarm, name, "left").await;
        }
    }

    async fn join(&self, session: &str) -> bool {
        let Some(swarm) = swarm_id_for_session(session) else {
            return false;
        };
        let name = {
            let mut members = self.state.members.write().await;
            let Some(member) = members.get_mut(session) else {
                return false;
            };
            self.state
                .swarms_by_id
                .write()
                .await
                .entry(swarm.clone())
                .or_default()
                .insert(session.to_owned());
            member.swarm_id = Some(swarm.clone());
            member.friendly_name.clone()
        };
        crate::server::harness_listener::federation::governance::member_joined(&swarm, session);
        self.publish(session, swarm.clone(), name, "joined").await;
        broadcast_swarm_status(&swarm, &self.state.members, &self.state.swarms_by_id).await;
        persist_swarm_state_for(&swarm, &self.state).await;
        true
    }

    async fn publish(&self, session: &str, swarm: String, name: Option<String>, action: &str) {
        record_swarm_event(
            self.history,
            self.counter,
            self.events,
            session.to_owned(),
            name,
            Some(swarm),
            SwarmEventType::MemberChange {
                action: action.to_owned(),
            },
        )
        .await;
    }
}
