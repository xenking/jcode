//! Route a direct message to a session on another daemon when `to_session` is
//! a remote address this daemon has linked for the sender, such as
//! `fox@ai-core`. Every other message takes the local path unchanged.

use crate::protocol::{CommDeliveryMode, ServerEvent};
use crate::server::client_writer::send_client_event_best_effort;
use crate::server::harness_listener::federation::{
    Link, RemoteAddress, linked_target, send_direct_message,
};
use crate::server::{
    ClientConnectionInfo, SessionAgents, SessionInterruptQueues, SwarmEvent, SwarmEventType,
    SwarmMember, client_comm_message, record_swarm_event_for_session, truncate_detail,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use tokio::sync::{RwLock, broadcast, mpsc};

type ChannelSubscriptions = Arc<RwLock<HashMap<String, HashMap<String, HashSet<String>>>>>;

#[expect(
    clippy::too_many_arguments,
    reason = "same request fields and fanout state as the local message handler it fronts"
)]
pub(in crate::server) async fn handle_comm_message(
    id: u64,
    from_session: String,
    message: String,
    to_session: Option<String>,
    channel: Option<String>,
    delivery: Option<CommDeliveryMode>,
    wake: Option<bool>,
    tldr: Option<String>,
    to_swarm: Option<String>,
    recipient_swarm: bool,
    require_target: bool,
    client_event_tx: &mpsc::UnboundedSender<ServerEvent>,
    sessions: &SessionAgents,
    soft_interrupt_queues: &SessionInterruptQueues,
    swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    swarms_by_id: &Arc<RwLock<HashMap<String, HashSet<String>>>>,
    channel_subscriptions: &ChannelSubscriptions,
    event_history: &Arc<RwLock<VecDeque<SwarmEvent>>>,
    event_counter: &Arc<AtomicU64>,
    swarm_event_tx: &broadcast::Sender<SwarmEvent>,
    client_connections: &Arc<RwLock<HashMap<String, ClientConnectionInfo>>>,
) {
    let remote = (channel.is_none() && to_swarm.is_none() && !recipient_swarm)
        .then(|| {
            to_session
                .as_deref()
                .and_then(|target| linked_target(&from_session, target))
                .or_else(|| {
                    crate::server::harness_listener::federation::spawn::worker_parent_link(
                        &from_session,
                    )
                    .filter(|(link, _)| {
                        to_session.as_deref().is_none_or(|target| {
                            let target = target.trim();
                            target.is_empty()
                                || target.eq_ignore_ascii_case("coordinator")
                                || target == link.remote.as_str()
                        })
                    })
                    .map(|(link, _)| link)
                })
        })
        .flatten();
    if let Some(link) = remote {
        let sent = send_remote(id, &link, &message, delivery, tldr, client_event_tx).await;
        if sent {
            // Keep the swarm's own history of what this session sent.
            jcode_base::swarm_traffic::record(
                &from_session,
                &link.address.to_string(),
                false,
                &message,
            );
            record_swarm_event_for_session(
                &from_session,
                SwarmEventType::Notification {
                    notification_type: "remote_dm".into(),
                    message: truncate_detail(&format!("to {}: {message}", link.address), 220),
                },
                swarm_members,
                event_history,
                event_counter,
                swarm_event_tx,
            )
            .await;
        }
        return;
    }
    if let Some(target) = to_session.as_deref()
        && let Ok(address) = target.trim().parse::<RemoteAddress>()
    {
        let event = ServerEvent::Error {
            id,
            message: format!(
                "No link to {address}: this session has no pairing to that machine's session. A remote spawn creates one for its seat; otherwise pair both sessions with `jcode iroh link <local-session> {address} <endpoint-id> <remote-session>` on each daemon."
            ),
            retry_after_secs: None,
        };
        send_client_event_best_effort(
            client_event_tx,
            event,
            "client_comm_remote: unlinked address",
        );
        return;
    }
    client_comm_message::handle_comm_message(
        id,
        from_session,
        message,
        to_session,
        channel,
        delivery,
        wake,
        tldr,
        to_swarm,
        recipient_swarm,
        require_target,
        client_event_tx,
        sessions,
        soft_interrupt_queues,
        swarm_members,
        swarms_by_id,
        channel_subscriptions,
        event_history,
        event_counter,
        swarm_event_tx,
        client_connections,
    )
    .await;
}

/// Send and answer the request. Returns whether the receiver accepted it.
async fn send_remote(
    id: u64,
    link: &Link,
    message: &str,
    delivery: Option<CommDeliveryMode>,
    tldr: Option<String>,
    client_event_tx: &mpsc::UnboundedSender<ServerEvent>,
) -> bool {
    // A DM wakes its recipient unless `delivery` says otherwise, as locally.
    let result = if delivery.is_some_and(|mode| mode != CommDeliveryMode::Wake) {
        Err(anyhow::anyhow!(
            "A message to {} always wakes its recipient. Omit delivery or use delivery=wake.",
            link.address
        ))
    } else {
        send_direct_message(link, message.to_owned(), tldr).await
    };
    let event = match result {
        Ok(receipt) => ServerEvent::RuntimeCommandResult {
            id,
            command: "swarm_message".into(),
            data: serde_json::json!({
                "status": "sent",
                "outcome": "delivered",
                "external_target": link.address.to_string(),
                "message_id": receipt.message.to_string(),
            }),
            message: String::new(),
        },
        Err(error) => ServerEvent::Error {
            id,
            message: format!("{error:#}"),
            retry_after_secs: None,
        },
    };
    let done = matches!(event, ServerEvent::RuntimeCommandResult { .. });
    send_client_event_best_effort(client_event_tx, event, "client_comm_remote: result");
    if done {
        send_client_event_best_effort(
            client_event_tx,
            ServerEvent::Done { id },
            "client_comm_remote: Done",
        );
    }
    done
}
