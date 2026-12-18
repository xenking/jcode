//! `jcode/federation/1` on the iroh endpoint: serve requests from admitted
//! `daemon` peers, and carry this daemon's own requests to its peers over one
//! pooled connection each.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex as SyncMutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, TransportAddr,
    endpoint::{Connection, RecvStream, SendStream},
};
use tokio::sync::{
    Mutex,
    broadcast::{self, error::RecvError},
};
use tokio::time::Instant as AsyncInstant;

use super::frames::{read_frame, write_frame};
use super::{PeerAllowlist, PeerRole, blobs, policy::Policy};
use crate::server::harness_listener::federation::{
    Federation, Outgoing,
    blobs::AttachmentAttempt,
    governance::Governance,
    wire::{
        self, Command, Cursor, DaemonId, Event, FEDERATION_ALPN, Hello, Operation, Refusal,
        RefusalKind, Reply, Request,
        blob::{MAX_PULL_TIME, REPLY_MARGIN},
        roster::{RosterRequest, SeatBinding, SeatEvent},
    },
};

#[path = "roster_stream.rs"]
mod roster_stream;

/// What the listener serves to an admitted `daemon` peer.
pub(super) trait Inbound: Send + Sync + 'static {
    fn governance(&self) -> Option<Arc<Governance>> {
        None
    }

    fn blob_store(&self) -> Option<Arc<super::blobs::BlobStore>> {
        None
    }

    fn attached(
        &self,
        _peer: DaemonId,
        _command: Command,
        _endpoint: Endpoint,
        _attempt: AttachmentAttempt,
    ) -> impl Future<Output = Reply> + Send {
        std::future::ready(Reply::Refused(Refusal::new(
            RefusalKind::Unsupported,
            "attachments unavailable",
        )))
    }

    fn handle(&self, peer: DaemonId, request: Request) -> Reply;
    fn hello(&self) -> Hello {
        Hello::new(1)
    }
    fn stream_roster(
        &self,
        _peer: DaemonId,
        _binding: &SeatBinding,
        _after: Cursor,
    ) -> Result<(Vec<SeatEvent>, broadcast::Receiver<SeatEvent>), Refusal> {
        Err(no_roster())
    }
    fn roster_head(&self, _peer: DaemonId, _binding: &SeatBinding) -> Result<Cursor, Refusal> {
        Err(no_roster())
    }
    fn events_after(
        &self,
        peer: DaemonId,
        after: Cursor,
    ) -> (Vec<Event>, broadcast::Receiver<(DaemonId, Event)>);
}

impl Inbound for Federation {
    fn governance(&self) -> Option<Arc<Governance>> {
        Federation::governance(self)
    }

    fn blob_store(&self) -> Option<Arc<super::blobs::BlobStore>> {
        Some(Federation::blob_store(self))
    }

    fn handle(&self, peer: DaemonId, request: Request) -> Reply {
        Federation::handle(self, peer, request)
    }

    fn hello(&self) -> Hello {
        Federation::hello(self)
    }

    async fn attached(
        &self,
        peer: DaemonId,
        command: Command,
        endpoint: Endpoint,
        attempt: AttachmentAttempt,
    ) -> Reply {
        let fetcher = blobs::Fetcher::new(endpoint, self.blob_store(), peer);
        self.receive_attached(peer, command, attempt, fetcher.limits(), |offer| {
            fetcher.pull(offer)
        })
        .await
    }

    fn stream_roster(
        &self,
        peer: DaemonId,
        binding: &SeatBinding,
        after: Cursor,
    ) -> Result<(Vec<SeatEvent>, broadcast::Receiver<SeatEvent>), Refusal> {
        Federation::stream_roster(self, peer, binding, after)
    }

    fn roster_head(&self, peer: DaemonId, binding: &SeatBinding) -> Result<Cursor, Refusal> {
        Federation::roster_head(self, peer, binding)
    }

    fn events_after(
        &self,
        peer: DaemonId,
        after: Cursor,
    ) -> (Vec<Event>, broadcast::Receiver<(DaemonId, Event)>) {
        Federation::events_after(self, peer, after)
    }
}

fn no_roster() -> Refusal {
    Refusal::new(RefusalKind::Unsupported, "no roster on this listener")
}

pub(super) fn daemon_id(id: EndpointId) -> DaemonId {
    DaemonId::from_bytes(*id.as_bytes())
}

/// Answer one stream from an admitted `daemon` peer.
pub(super) async fn serve_stream<F: Inbound>(
    peer: DaemonId,
    federation: Arc<F>,
    endpoint: Endpoint,
    pool: Arc<Pool>,
    connection: Connection,
    mut send: SendStream,
    mut recv: RecvStream,
) -> Result<()> {
    let request = read_frame::<Request>(&mut recv).await?;
    if let Request::Hello(hello) = &request {
        if let Ok(id) = EndpointId::from_bytes(peer.as_bytes()) {
            if let Some(minor) = federation.hello().common_minor(hello) {
                pool.remember_inbound(id, connection, minor);
            }
            if !hello.addrs.is_empty() && pool.direct_addrs(id) != hello.addrs {
                pool.remember_direct_addrs(id, hello.addrs.iter().copied());
                crate::logging::event_info(
                    "FEDERATION_PEER_ADDR",
                    vec![
                        ("peer", peer.to_string()),
                        (
                            "addr",
                            hello
                                .addrs
                                .iter()
                                .map(SocketAddr::to_string)
                                .collect::<Vec<_>>()
                                .join(","),
                        ),
                    ],
                );
            }
        }
    }
    match request {
        Request::Subscribe { after } => {
            stream_events(peer, federation.as_ref(), after, &mut send).await
        }
        Request::Roster(RosterRequest::Subscribe { binding, after }) => {
            roster_stream::serve(peer, federation.as_ref(), &binding, after, &mut send).await
        }
        Request::Command(command)
            if matches!(command.body, Operation::AttachedDirectMessage(_)) =>
        {
            let budget = command
                .pull_timeout_ms
                .map_or(MAX_PULL_TIME, |ms| Duration::from_millis(u64::from(ms)));
            let (attempt, _response) = AttachmentAttempt::open(budget);
            let reply = tokio::select! {
                biased;
                stopped = send.stopped() => {
                    if let Err(error) = stopped {
                        crate::logging::debug(&format!("attached message stream from {peer} closed: {error}"));
                    }
                    return Ok(());
                }
                reply = federation.attached(peer, command, endpoint, attempt) => reply,
            };
            write_frame(&mut send, &reply).await?;
            send.finish()?;
            Ok(())
        }
        request => {
            let reply =
                tokio::task::spawn_blocking(move || federation.handle(peer, request)).await?;
            write_frame(&mut send, &reply).await?;
            send.finish()?;
            Ok(())
        }
    }
}

/// Replay `peer`'s events after `after`, then follow new ones until the
/// stream closes.
async fn stream_events<F: Inbound>(
    peer: DaemonId,
    federation: &F,
    after: Cursor,
    send: &mut SendStream,
) -> Result<()> {
    let mut sent = after;
    loop {
        let (replay, mut live) = federation.events_after(peer, sent);
        for event in replay {
            sent = event.cursor;
            write_frame(send, &Reply::Event(event)).await?;
        }
        loop {
            match live.recv().await {
                Ok((owner, event)) if owner == peer && event.cursor == sent.next() => {
                    sent = event.cursor;
                    write_frame(send, &Reply::Event(event)).await?;
                }
                // A gap in the feed: replay from the last event sent.
                Ok((owner, event)) if owner == peer && event.cursor > sent => break,
                Ok(_) => {}
                // Fell behind the feed: replay from the last event sent.
                Err(RecvError::Lagged(_)) => break,
                Err(RecvError::Closed) => return Ok(()),
            }
        }
    }
}

/// Connections this daemon opened to its peers, one per peer.
#[derive(Default)]
pub(super) struct Pool {
    slots: SyncMutex<HashMap<EndpointId, Arc<Mutex<Option<Connected>>>>>,
    inbound: SyncMutex<HashMap<EndpointId, Connected>>,
    /// Direct addresses peers dialed in from, so a redial after a peer restart
    /// does not wait for iroh to expire the dead path.
    hints: SyncMutex<HashMap<EndpointId, Vec<SocketAddr>>>,
}

#[derive(Clone)]
pub(super) struct Connected {
    pub(super) conn: Connection,
    pub(super) minor: u16,
}

impl Pool {
    fn slot(&self, id: EndpointId) -> Arc<Mutex<Option<Connected>>> {
        let mut slots = self.slots.lock().unwrap_or_else(|error| error.into_inner());
        Arc::clone(slots.entry(id).or_default())
    }

    pub(super) fn remember_direct_addrs(
        &self,
        id: EndpointId,
        addrs: impl IntoIterator<Item = SocketAddr>,
    ) {
        let mut hints = self.hints.lock().unwrap_or_else(|error| error.into_inner());
        let mut addrs: Vec<SocketAddr> = addrs.into_iter().collect();
        addrs.sort();
        addrs.dedup();
        if !addrs.is_empty() {
            hints.insert(id, addrs);
        }
    }

    pub(super) fn direct_addrs(&self, id: EndpointId) -> Vec<SocketAddr> {
        let hints = self.hints.lock().unwrap_or_else(|error| error.into_inner());
        match hints.get(&id) {
            Some(addrs) => addrs.clone(),
            None => Vec::new(),
        }
    }

    /// Reuse the authenticated connection a peer dialed in, so a restart is
    /// reachable without waiting for iroh to drop the dead path.
    fn remember_inbound(&self, id: EndpointId, conn: Connection, minor: u16) {
        self.inbound
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(id, Connected { conn, minor });
    }

    pub(super) fn inbound_connection(&self, id: EndpointId) -> Option<Connected> {
        let mut inbound = self
            .inbound
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match inbound
            .get(&id)
            .filter(|open| open.conn.close_reason().is_none())
        {
            Some(open) => Some(open.clone()),
            None => {
                inbound.remove(&id);
                None
            }
        }
    }
}

/// Carry local sessions' requests to peer daemons until the endpoint closes.
pub(super) async fn carry_outgoing(
    endpoint: Endpoint,
    policy: Arc<Policy>,
    federation: Arc<Federation>,
    pool: Arc<Pool>,
) {
    let Some(mut outbox) = federation.take_outbox() else {
        return;
    };
    tokio::select! {
        () = roster_stream::follow_bindings(&endpoint, &policy, &federation, &pool) => {}
        () = carry_requests(&endpoint, &policy, &federation, &pool, &mut outbox) => {}
    }
}

async fn carry_requests(
    endpoint: &Endpoint,
    policy: &Arc<Policy>,
    federation: &Arc<Federation>,
    pool: &Arc<Pool>,
    outbox: &mut tokio::sync::mpsc::UnboundedReceiver<Outgoing>,
) {
    while let Some(Outgoing {
        peer,
        request,
        reply_deadline,
        mut reply,
    }) = outbox.recv().await
    {
        let (endpoint, policy, federation, pool) = (
            endpoint.clone(),
            Arc::clone(policy),
            Arc::clone(federation),
            Arc::clone(pool),
        );
        tokio::spawn(async move {
            tokio::select! {
                result = carry(&endpoint, &policy, &federation, &pool, peer, request, reply_deadline) => {
                    if reply.send(result).is_err() {
                        crate::logging::debug(&format!(
                            "federation reply from {peer} dropped: the sender stopped waiting"
                        ));
                    }
                }
                () = reply.closed() => {}
            }
        });
    }
}

async fn carry(
    endpoint: &Endpoint,
    policy: &Arc<Policy>,
    federation: &Arc<Federation>,
    pool: &Arc<Pool>,
    peer: DaemonId,
    mut request: Request,
    reply_deadline: AsyncInstant,
) -> Result<Reply> {
    let connected = match peer_connection(endpoint, policy, federation, pool, peer).await? {
        Ok(connected) => connected,
        Err(refusal) if matches!(request, Request::Roster(_)) => {
            return Ok(Reply::Refused(refusal));
        }
        Err(refusal) => return Err(anyhow!(refusal.detail)),
    };
    if matches!(request, Request::Roster(_)) && connected.minor < wire::roster::MINOR {
        return Ok(Reply::Refused(Refusal::new(
            RefusalKind::Unsupported,
            "peer does not support the federation roster",
        )));
    }
    if let Request::Command(command) = &request
        && let Operation::Budget(action) = &command.body
        && matches!(
            action,
            wire::budget::BudgetOperation::ExtensionRequest { .. }
                | wire::budget::BudgetOperation::ExtensionDenied { .. }
        )
        && connected.minor < wire::budget::MINOR
    {
        return Ok(Reply::Refused(Refusal::new(
            RefusalKind::Unsupported,
            format!(
                "the peer's daemon cannot extend budgets: federation minor {} is below {}",
                connected.minor,
                wire::budget::MINOR
            ),
        )));
    }
    if let Request::Command(command) = &mut request
        && matches!(command.body, Operation::AttachedDirectMessage(_))
    {
        let budget = reply_deadline
            .saturating_duration_since(AsyncInstant::now())
            .saturating_sub(REPLY_MARGIN)
            .min(MAX_PULL_TIME);
        command.pull_timeout_ms = Some(budget.as_millis() as u32);
    }
    let result = exchange(&connected.conn, &request).await;
    if result.is_err() {
        connected.conn.close(0u32.into(), b"request failed");
    }
    result
}

async fn peer_connection(
    endpoint: &Endpoint,
    policy: &Arc<Policy>,
    federation: &Arc<Federation>,
    pool: &Arc<Pool>,
    peer: DaemonId,
) -> Result<Result<Connected, Refusal>> {
    let id = EndpointId::from_bytes(peer.as_bytes()).context("invalid daemon ID")?;
    if policy.peers().borrow().role(id) != Some(PeerRole::Daemon) {
        return Ok(Err(Refusal::new(
            RefusalKind::NotVisible,
            format!(
                "{peer} is not allowed here with the daemon role. Run `jcode iroh allow {peer} <label> --role daemon`"
            ),
        )));
    }
    let slot = pool.slot(id);
    let connection = {
        let mut slot = slot.lock().await;
        match slot
            .as_ref()
            .filter(|open| open.conn.close_reason().is_none())
        {
            Some(open) => open.clone(),
            None => match pool.inbound_connection(id) {
                Some(open) => {
                    *slot = Some(open.clone());
                    open
                }
                None => {
                    let opened = connect(
                        endpoint,
                        policy,
                        federation,
                        id,
                        &pool.direct_addrs(id),
                        pool,
                    )
                    .await?;
                    if let Some(path) = opened.conn.paths().iter().find(|path| path.is_selected())
                        && let TransportAddr::Ip(addr) = path.remote_addr()
                    {
                        pool.remember_direct_addrs(id, [*addr]);
                    }
                    *slot = Some(opened.clone());
                    opened
                }
            },
        }
    };
    Ok(Ok(connection))
}

/// Build the dial address: the last direct address the peer dialed in from
/// (when we have one) keeps a redial off iroh's dead-path cache.
pub(super) fn dial_addr(id: EndpointId, hints: &[SocketAddr]) -> EndpointAddr {
    EndpointAddr::new(id).with_addrs(hints.iter().copied().map(TransportAddr::Ip))
}

/// Dial a federation peer without the hello exchange. Used by reconnect tests.
pub(super) async fn dial(
    endpoint: &Endpoint,
    id: EndpointId,
    hints: &[SocketAddr],
) -> Result<Connection> {
    endpoint
        .connect(dial_addr(id, hints), FEDERATION_ALPN)
        .await
        .with_context(|| format!("connect to daemon {id}"))
}

async fn connect(
    endpoint: &Endpoint,
    policy: &Arc<Policy>,
    federation: &Arc<Federation>,
    id: EndpointId,
    hints: &[SocketAddr],
    pool: &Arc<Pool>,
) -> Result<Connected> {
    let started = Instant::now();
    let connection = dial(endpoint, id, hints).await?;
    let ours = federation
        .hello()
        .with_addrs(endpoint.addr().ip_addrs().copied());
    let theirs = match exchange(&connection, &Request::Hello(ours.clone())).await? {
        Reply::Hello(hello) => hello,
        other => return Err(anyhow!("daemon {id} answered hello with {other:?}")),
    };
    tokio::spawn(serve_outgoing(
        connection.clone(),
        Arc::clone(federation),
        endpoint.clone(),
        Arc::clone(pool),
        daemon_id(id),
        policy.peers(),
    ));
    let minor = ours.common_minor(&theirs).with_context(|| {
        format!(
            "daemon {id} speaks federation minor {:?}, this build {:?}",
            theirs.minor, ours.minor,
        )
    })?;
    let path = connection
        .paths()
        .iter()
        .find(|path| path.is_selected())
        .map(|path| format!("{:?} rtt={:?}", path.remote_addr(), path.rtt()))
        .unwrap_or_else(|| "none".into());
    crate::logging::event_info(
        "FEDERATION_CONNECT",
        vec![
            ("peer", id.to_string()),
            ("setup_us", started.elapsed().as_micros().to_string()),
            ("peer_boot", theirs.boot.to_string()),
            ("path", path),
        ],
    );
    tokio::spawn(follow_events(
        connection.clone(),
        Arc::clone(federation),
        daemon_id(id),
    ));
    Ok(Connected {
        conn: connection,
        minor,
    })
}

/// Serve requests the peer sends back over a connection this daemon dialed.
pub(super) async fn serve_outgoing<F: Inbound>(
    connection: Connection,
    federation: Arc<F>,
    endpoint: Endpoint,
    pool: Arc<Pool>,
    peer: DaemonId,
    mut peers: tokio::sync::watch::Receiver<Arc<PeerAllowlist>>,
) {
    loop {
        let (send, recv) = tokio::select! {
            changed = peers.changed() => {
                if changed.is_err()
                    || peers.borrow_and_update().role(connection.remote_id())
                        != Some(PeerRole::Daemon)
                {
                    connection.close(2u32.into(), b"peer access changed");
                    return;
                }
                continue;
            }
            stream = connection.accept_bi() => match stream {
                Ok(stream) => stream,
                Err(_) => return,
            },
        };
        let (federation, endpoint, pool, connection) = (
            Arc::clone(&federation),
            endpoint.clone(),
            Arc::clone(&pool),
            connection.clone(),
        );
        tokio::spawn(async move {
            if let Err(error) =
                serve_stream(peer, federation, endpoint, pool, connection, send, recv).await
            {
                crate::logging::debug(&format!("iroh federation reverse stream ended: {error:#}"));
            }
        });
    }
}

async fn exchange(connection: &Connection, request: &Request) -> Result<Reply> {
    let (mut send, mut recv) = connection.open_bi().await?;
    write_frame(&mut send, request).await?;
    send.finish()?;
    read_frame(&mut recv).await
}

/// Read the peer's events for this daemon for as long as the connection lives.
async fn follow_events(connection: Connection, federation: Arc<Federation>, peer: DaemonId) {
    let result: Result<()> = async {
        let (mut send, mut recv) = connection.open_bi().await?;
        let after = federation.observed(peer);
        write_frame(&mut send, &Request::Subscribe { after }).await?;
        loop {
            match read_frame::<Reply>(&mut recv).await? {
                Reply::Event(event) => federation.observe(peer, event),
                other => return Err(anyhow!("expected an event, got {other:?}")),
            }
        }
    }
    .await;
    if let Err(error) = result {
        crate::logging::debug(&format!("federation events from {peer} ended: {error:#}"));
    }
}
