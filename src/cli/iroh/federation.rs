//! `jcode/federation/1` on the iroh endpoint: serve requests from admitted
//! `daemon` peers, and carry this daemon's own requests to its peers over one
//! pooled connection each.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex as SyncMutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use iroh::{
    Endpoint, EndpointAddr, EndpointId,
    endpoint::{Connection, RecvStream, SendStream},
};
use tokio::sync::{
    Mutex,
    broadcast::{self, error::RecvError},
};
use tokio::time::Instant as AsyncInstant;

use super::frames::{read_frame, write_frame};
use super::{PeerRole, blobs, policy::Policy};
use crate::server::harness_listener::federation::{
    Federation, Outgoing,
    blobs::AttachmentAttempt,
    wire::{
        Command, Cursor, DaemonId, Event, FEDERATION_ALPN, Operation, Refusal, RefusalKind, Reply,
        Request,
        blob::{MAX_PULL_TIME, REPLY_MARGIN},
    },
};

/// What the listener serves to an admitted `daemon` peer.
pub(super) trait Inbound: Send + Sync + 'static {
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
    fn events_after(
        &self,
        peer: DaemonId,
        after: Cursor,
    ) -> (Vec<Event>, broadcast::Receiver<(DaemonId, Event)>);
}

impl Inbound for Federation {
    fn blob_store(&self) -> Option<Arc<super::blobs::BlobStore>> {
        Some(Federation::blob_store(self))
    }

    fn handle(&self, peer: DaemonId, request: Request) -> Reply {
        Federation::handle(self, peer, request)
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

    fn events_after(
        &self,
        peer: DaemonId,
        after: Cursor,
    ) -> (Vec<Event>, broadcast::Receiver<(DaemonId, Event)>) {
        Federation::events_after(self, peer, after)
    }
}

pub(super) fn daemon_id(id: EndpointId) -> DaemonId {
    DaemonId::from_bytes(*id.as_bytes())
}

/// Answer one stream from an admitted `daemon` peer.
pub(super) async fn serve_stream<F: Inbound>(
    peer: DaemonId,
    federation: Arc<F>,
    endpoint: Endpoint,
    mut send: SendStream,
    mut recv: RecvStream,
) -> Result<()> {
    match read_frame::<Request>(&mut recv).await? {
        Request::Subscribe { after } => {
            stream_events(peer, federation.as_ref(), after, &mut send).await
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
struct Pool(SyncMutex<HashMap<EndpointId, Arc<Mutex<Option<Connection>>>>>);

impl Pool {
    fn slot(&self, id: EndpointId) -> Arc<Mutex<Option<Connection>>> {
        let mut slots = self.0.lock().unwrap_or_else(|error| error.into_inner());
        Arc::clone(slots.entry(id).or_default())
    }
}

/// Carry local sessions' requests to peer daemons until the endpoint closes.
pub(super) async fn carry_outgoing(
    endpoint: Endpoint,
    policy: Arc<Policy>,
    federation: Arc<Federation>,
) {
    let Some(mut outbox) = federation.take_outbox() else {
        return;
    };
    let pool = Arc::new(Pool::default());
    while let Some(Outgoing {
        peer,
        request,
        reply_deadline,
        mut reply,
    }) = outbox.recv().await
    {
        let (endpoint, policy, federation, pool) = (
            endpoint.clone(),
            Arc::clone(&policy),
            Arc::clone(&federation),
            Arc::clone(&pool),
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
    policy: &Policy,
    federation: &Arc<Federation>,
    pool: &Pool,
    peer: DaemonId,
    mut request: Request,
    reply_deadline: AsyncInstant,
) -> Result<Reply> {
    let id = EndpointId::from_bytes(peer.as_bytes()).context("invalid daemon ID")?;
    ensure!(
        policy.peers().borrow().role(id) == Some(PeerRole::Daemon),
        "{peer} is not allowed here with the daemon role. Run `jcode iroh allow {peer} <label> --role daemon`"
    );
    let slot = pool.slot(id);
    let connection = {
        let mut slot = slot.lock().await;
        match slot.as_ref().filter(|open| open.close_reason().is_none()) {
            Some(open) => open.clone(),
            None => {
                let opened = connect(endpoint, federation, id).await?;
                *slot = Some(opened.clone());
                opened
            }
        }
    };
    if let Request::Command(command) = &mut request
        && matches!(command.body, Operation::AttachedDirectMessage(_))
    {
        let budget = reply_deadline
            .saturating_duration_since(AsyncInstant::now())
            .saturating_sub(REPLY_MARGIN)
            .min(MAX_PULL_TIME);
        command.pull_timeout_ms = Some(budget.as_millis() as u32);
    }
    let result = exchange(&connection, &request).await;
    if result.is_err() {
        connection.close(0u32.into(), b"request failed");
    }
    result
}

async fn connect(
    endpoint: &Endpoint,
    federation: &Arc<Federation>,
    id: EndpointId,
) -> Result<Connection> {
    let started = Instant::now();
    let connection = endpoint
        .connect(EndpointAddr::new(id), FEDERATION_ALPN)
        .await
        .with_context(|| format!("connect to daemon {id}"))?;
    let ours = federation.hello();
    let theirs = match exchange(&connection, &Request::Hello(ours.clone())).await? {
        Reply::Hello(hello) => hello,
        other => return Err(anyhow!("daemon {id} answered hello with {other:?}")),
    };
    ensure!(
        ours.common_minor(&theirs).is_some(),
        "daemon {id} speaks federation minor {:?}, this build {:?}",
        theirs.minor,
        ours.minor
    );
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
    Ok(connection)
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
