use std::{collections::BTreeMap, sync::Arc, time::Duration};

use anyhow::{Result, anyhow, bail, ensure};
use iroh::{
    Endpoint, EndpointId,
    endpoint::{Connection, SendStream},
};
use tokio::{
    sync::broadcast::error::RecvError,
    task::JoinSet,
    time::{Instant, MissedTickBehavior, interval, timeout},
};

use super::{
    Federation, Inbound, PeerRole, Policy, Pool, exchange, peer_connection, read_frame, write_frame,
};
use crate::server::harness_listener::federation::{
    roster::{PULSE_INTERVAL, PathKind},
    wire::{
        Cursor, DaemonId, Refusal, RefusalKind, Reply, Request, SeatId,
        roster::{RosterReply, RosterRequest, SeatBinding},
    },
};

const INITIAL_RETRY: Duration = Duration::from_millis(250);
const MAX_RETRY: Duration = Duration::from_secs(5);
const IO_DEADLINE: Duration = Duration::from_secs(10);

pub(super) async fn serve<F: Inbound>(
    peer: DaemonId,
    federation: &F,
    binding: &SeatBinding,
    mut after: Cursor,
    send: &mut SendStream,
) -> Result<()> {
    let mut pulse = interval(PULSE_INTERVAL);
    pulse.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        let (replay, mut live) = match federation.stream_roster(peer, binding, after) {
            Ok(stream) => stream,
            Err(refusal) => return refuse(send, refusal).await,
        };
        for event in replay {
            write_frame(send, &Reply::Roster(RosterReply::Event(event))).await?;
            after = event.cursor;
        }
        loop {
            tokio::select! {
                _ = send.stopped() => return Ok(()),
                _ = pulse.tick() => {
                    let head = match federation.roster_head(peer, binding) {
                        Ok(head) => after.min(head),
                        Err(refusal) => return refuse(send, refusal).await,
                    };
                    write_frame(send, &Reply::Roster(RosterReply::Pulse { head })).await?;
                }
                result = live.recv() => match result {
                    Ok(event) => {
                        write_frame(send, &Reply::Roster(RosterReply::Event(event))).await?;
                        after = event.cursor;
                    }
                    Err(RecvError::Lagged(_)) => break,
                    Err(RecvError::Closed) => { send.finish()?; return Ok(()); }
                }
            }
        }
    }
}

async fn refuse(send: &mut SendStream, refusal: Refusal) -> Result<()> {
    write_frame(send, &Reply::Refused(refusal)).await?;
    send.finish()?;
    Ok(())
}

pub(super) async fn follow_bindings(
    endpoint: &Endpoint,
    policy: &Arc<Policy>,
    federation: &Arc<Federation>,
    pool: &Arc<Pool>,
) {
    let mut tasks = JoinSet::new();
    let mut running = BTreeMap::<SeatId, _>::new();
    let mut refresh = interval(Duration::from_secs(1));
    refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            Some(result) = tasks.join_next_with_id(), if !tasks.is_empty() => {
                let id = match result { Ok((id, ())) => id, Err(error) => error.id() };
                running.retain(|_, (_, _, handle): &mut (DaemonId, SeatBinding, tokio::task::AbortHandle)| handle.id() != id);
            }
            _ = refresh.tick() => {
                let bindings = federation.roster_bindings().into_iter()
                    .filter(|(id, _)| EndpointId::from_bytes(id.as_bytes()).is_ok_and(|id| policy.peers().borrow().role(id) == Some(PeerRole::Daemon)))
                    .map(|(peer, binding)| (binding.seat, (peer, binding)))
                    .collect::<BTreeMap<_, _>>();
                running.retain(|id, (peer, binding, handle)| {
                    let keep = bindings.get(id).is_some_and(|(wanted_peer, wanted_binding)| wanted_peer == peer && wanted_binding == binding);
                    if !keep { handle.abort(); }
                    keep
                });
                for (id, (peer, binding)) in bindings {
                    running.entry(id).or_insert_with(|| {
                        let (endpoint, policy, federation, pool, watched) = (endpoint.clone(), Arc::clone(policy), Arc::clone(federation), Arc::clone(pool), binding.clone());
                        let handle = tasks.spawn(async move { follow(&endpoint, &policy, &federation, &pool, peer, &watched).await; });
                        (peer, binding, handle)
                    });
                }
            }
        }
    }
}

async fn follow(
    endpoint: &Endpoint,
    policy: &Arc<Policy>,
    federation: &Arc<Federation>,
    pool: &Arc<Pool>,
    peer: DaemonId,
    binding: &SeatBinding,
) {
    let mut pause = INITIAL_RETRY;
    while let Some(after) = federation.roster_resume_cursor(peer, binding) {
        let mut failed_on = None;
        let result = async {
            let connected = timeout(
                IO_DEADLINE,
                peer_connection(endpoint, policy, federation, pool, peer),
            )
            .await??
            .map_err(|error| anyhow!(error.detail))?;
            ensure!(
                connected.minor >= super::wire::roster::MINOR,
                "peer does not support the federation roster"
            );
            failed_on = Some(connected.conn.stable_id());
            consume(
                &connected.conn,
                federation,
                peer,
                binding,
                after,
                &mut pause,
            )
            .await
        }
        .await;
        if let Err(error) = result {
            crate::logging::warn(&format!("federation roster stream from {peer}: {error:#}"));
            // A dropped connection can stay in the pool without a close reason;
            // drop it so the next attempt dials the peer fresh.
            if let (Some(stable), Ok(id)) = (failed_on, EndpointId::from_bytes(peer.as_bytes())) {
                let slot = pool.slot(id);
                let mut slot = slot.lock().await;
                if slot
                    .as_ref()
                    .is_some_and(|open| open.conn.stable_id() == stable)
                {
                    *slot = None;
                }
            }
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(MAX_RETRY);
    }
}

async fn consume(
    connection: &Connection,
    federation: &Federation,
    peer: DaemonId,
    binding: &SeatBinding,
    after: Cursor,
    pause: &mut Duration,
) -> Result<()> {
    let (mut send, mut recv) = connection.open_bi().await?;
    write_frame(
        &mut send,
        &Request::Roster(RosterRequest::Subscribe {
            binding: binding.clone(),
            after,
        }),
    )
    .await?;
    send.finish()?;
    let mut recovery = Recovery::default();
    let mut previous_path = None;
    loop {
        let reply = match timeout(IO_DEADLINE, read_frame::<Reply>(&mut recv)).await?? {
            Reply::Roster(reply @ (RosterReply::Pulse { .. } | RosterReply::Event(_))) => reply,
            Reply::Refused(refusal) => bail!("roster stream refused: {}", refusal.detail),
            other => bail!("invalid roster stream reply: {other:?}"),
        };
        *pause = INITIAL_RETRY;
        let (path, address) = selected_path(connection);
        if previous_path.as_ref() != Some(&address) {
            crate::logging::event_info(
                "FEDERATION_ROSTER_PATH",
                vec![("peer", peer.to_string()), ("selected", address.clone())],
            );
            previous_path = Some(address);
        }
        let gap =
            tokio::task::block_in_place(|| federation.observe_roster(peer, binding, reply, path))?;
        if gap && recovery.ready() {
            let query = Request::Roster(RosterRequest::Snapshot {
                binding: binding.clone(),
            });
            let answer = timeout(Duration::from_secs(2), exchange(connection, &query)).await;
            match answer {
                Ok(Ok(Reply::Roster(reply @ RosterReply::Snapshot { .. }))) => {
                    if tokio::task::block_in_place(|| {
                        federation.observe_roster(peer, binding, reply, path)
                    })? {
                        recovery.retry();
                    } else {
                        recovery = Recovery::default();
                    }
                }
                Ok(Ok(Reply::Refused(refusal))) if refusal.kind != RefusalKind::Unavailable => {
                    crate::logging::warn(&format!(
                        "federation roster snapshot refused by {peer}: {}",
                        refusal.detail
                    ));
                    recovery.refuse();
                }
                other => {
                    crate::logging::debug(&format!(
                        "federation roster snapshot retry from {peer}: {other:?}"
                    ));
                    recovery.retry();
                }
            }
        }
    }
}

#[derive(Default)]
struct Recovery {
    refused: bool,
    retry_at: Option<Instant>,
    delay: Option<Duration>,
}

impl Recovery {
    fn refuse(&mut self) {
        self.refused = true;
    }
    fn ready(&self) -> bool {
        !self.refused && self.retry_at.is_none_or(|at| Instant::now() >= at)
    }

    fn retry(&mut self) {
        let pause = self
            .delay
            .map_or(INITIAL_RETRY, |delay| (delay * 2).min(MAX_RETRY));
        self.delay = Some(pause);
        self.retry_at = Some(Instant::now() + pause);
    }
}

fn selected_path(connection: &Connection) -> (PathKind, String) {
    match connection.paths().iter().find(|path| path.is_selected()) {
        Some(path) if path.is_relay() => (PathKind::Relayed, format!("{:?}", path.remote_addr())),
        Some(path) if path.is_ip() => (PathKind::Direct, format!("{:?}", path.remote_addr())),
        _ => (PathKind::Unknown, "none".into()),
    }
}
