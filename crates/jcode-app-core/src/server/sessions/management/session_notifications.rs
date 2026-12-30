use super::{
    SessionAgents, SessionInterruptQueues, SwarmEvent, SwarmMember, fanout_session_event,
    queue_soft_interrupt_for_session,
};
use crate::protocol::{NotificationType, ServerEvent};
use jcode_agent_runtime::SoftInterruptSource;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio::sync::{RwLock, broadcast, mpsc};

pub(in crate::server) struct NotifySessionContext<'a> {
    pub sessions: &'a SessionAgents,
    pub soft_interrupt_queues: &'a SessionInterruptQueues,
    pub swarm_members: &'a Arc<RwLock<HashMap<String, SwarmMember>>>,
    pub swarms_by_id: &'a Arc<RwLock<HashMap<String, HashSet<String>>>>,
    pub event_history: &'a Arc<RwLock<std::collections::VecDeque<SwarmEvent>>>,
    pub event_counter: &'a Arc<std::sync::atomic::AtomicU64>,
    pub swarm_event_tx: &'a broadcast::Sender<SwarmEvent>,
    pub client_event_tx: &'a mpsc::UnboundedSender<ServerEvent>,
}

pub(in crate::server) async fn handle_notify_session(
    id: u64,
    session_id: String,
    message: String,
    ctx: NotifySessionContext<'_>,
) -> bool {
    let kind = jcode_session_types::WakeKind::Scheduled;
    let ran_immediately = super::live_turn::accept_automatic_wake(
        &session_id,
        kind,
        &message,
        None,
        ctx.sessions,
        super::live_turn::LiveTurnSwarmContext::new(
            ctx.swarm_members,
            ctx.swarms_by_id,
            ctx.event_history,
            ctx.event_counter,
            ctx.swarm_event_tx,
        ),
        None,
    )
    .await
    .unwrap_or(false);

    let notified = if ran_immediately {
        false
    } else {
        let members = ctx.swarm_members.read().await;
        if members.contains_key(&session_id) {
            drop(members);
            fanout_session_event(
                ctx.swarm_members,
                &session_id,
                ServerEvent::Notification {
                    from_session: "schedule".to_string(),
                    from_name: Some("scheduled task".to_string()),
                    notification_type: NotificationType::Message {
                        scope: Some("scheduled".to_string()),
                        channel: None,
                        tldr: None,
                    },
                    message: message.clone(),
                },
            )
            .await
                > 0
        } else {
            false
        }
    };

    let queued_interrupt = if ran_immediately {
        false
    } else {
        queue_soft_interrupt_for_session(
            &session_id,
            message.clone(),
            false,
            SoftInterruptSource::AutomaticWake(kind),
            ctx.soft_interrupt_queues,
            ctx.sessions,
        )
        .await
    };

    if ran_immediately || notified || queued_interrupt {
        let _ = ctx.client_event_tx.send(ServerEvent::Done { id });
        true
    } else {
        let _ = ctx.client_event_tx.send(ServerEvent::Error {
            id,
            message: format!("Session '{}' is not currently live", session_id),
            retry_after_secs: None,
        });
        false
    }
}

/// A user pressed something in an agent applet: store its state, publish, then
/// resolve a waiting `applet` tool call or wake the agent that mounted it (a
/// worker, for a card it showed here) like a notification.
#[allow(clippy::too_many_arguments)]
pub(in crate::server) async fn handle_applet_action(
    id: u64,
    session_id: String,
    instance: String,
    action: jcode_applet_types::Action,
    state: serde_json::Value,
    source_key: Option<String>,
    attachments: Option<(u64, Vec<crate::protocol::ReplyAttachment>)>,
    ctx: NotifySessionContext<'_>,
) {
    let (revision, files) = match attachments {
        None => (None, None),
        Some((revision, parts)) => {
            match crate::attachment::reply::Files::prepare(&session_id, parts).await {
                Ok(files) => (Some(revision), Some(files)),
                Err(_) => {
                    let _ = ctx.client_event_tx.send(ServerEvent::Error {
                        id,
                        message: "Invalid or unavailable reply files.".into(),
                        retry_after_secs: None,
                    });
                    return;
                }
            }
        }
    };
    let message_for = |inst: &jcode_applet_types::Instance, local: &str| {
        let mut message = crate::tool::applet::format_action_message(
            local,
            &inst.document.title,
            &action,
            &inst.document.state,
            source_key.as_deref(),
        );
        if let Some(files) = &files {
            let note = files.applet_note(
                &inst.document.view,
                &action,
                source_key.as_deref(),
                &inst.document.state,
            )?;
            message.push_str(&note);
        }
        Ok(message)
    };
    let stored = match crate::applets::record_checked_action(
        &session_id,
        &instance,
        state,
        revision,
        message_for,
    ) {
        Ok(stored) => stored,
        Err(error) => {
            let _ = ctx.client_event_tx.send(ServerEvent::Error {
                id,
                message: error.to_string(),
                retry_after_secs: None,
            });
            return;
        }
    };
    let (snapshot, route) = stored;
    crate::tool::applet::publish(&session_id, snapshot);
    match route {
        crate::applets::ActionRoute::OwnerWait => {
            if let Some(files) = files {
                files.commit();
            }
            crate::tool::applet::wake_owner_waits();
            let _ = ctx.client_event_tx.send(ServerEvent::Done { id });
        }
        crate::applets::ActionRoute::Notify {
            session_id: requester,
            message,
        } => {
            if handle_notify_session(id, requester, message, ctx).await
                && let Some(files) = files
            {
                files.commit();
            }
        }
    }
}

/// The user closed an agent applet. No agent wake.
pub(in crate::server) fn handle_close_applet(
    id: u64,
    session_id: String,
    instance: String,
    client_event_tx: &mpsc::UnboundedSender<ServerEvent>,
) {
    match crate::applets::close(&session_id, &instance) {
        Ok((snapshot, _)) => {
            crate::tool::applet::publish(&session_id, snapshot);
            crate::tool::applet::wake_owner_waits();
            let _ = client_event_tx.send(ServerEvent::Done { id });
        }
        Err(error) => {
            let _ = client_event_tx.send(ServerEvent::Error {
                id,
                message: error.to_string(),
                retry_after_secs: None,
            });
        }
    }
}
