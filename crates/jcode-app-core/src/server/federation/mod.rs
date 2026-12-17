//! Daemon-to-daemon federation over `jcode/federation/1`.
//!
//! This daemon is both a receiver and a sender. As a receiver it keeps one
//! receipt per accepted operation and an event stream per sending daemon
//! ([`inbox`]). As a sender it resolves `name@peer` addresses through its own
//! links and retries one operation ID until it gets a receipt ([`send`]). The
//! network listener owns the QUIC endpoint and calls in through
//! [`Federation`]. Only peers the listener admitted with the `daemon` role
//! reach it, and no operation here starts a session, runs a tool or reads a
//! transcript for the peer.
//!
//! State lives under `$JCODE_HOME/federation/`: `links`, `inbox/`,
//! `observed/` and `boot`.

mod inbox;
mod links;
mod observed;
mod presentation;
pub mod roster;
mod send;
#[cfg(test)]
mod tests;
mod wake;

use std::{
    path::Path,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use anyhow::{Context, Result};
pub use jcode_federation_types as wire;
use jcode_federation_types::{
    Cursor, DaemonId, Event, Hello, Refusal, RefusalKind, Reply, Request,
    roster::{RosterReply, SeatBinding, SeatEvent},
};
pub use links::{Link, Links, RemoteAddress};
pub use send::Outgoing;
pub(in crate::server) use send::{linked_target, send_direct_message};
use tokio::sync::{broadcast, mpsc};

use inbox::Inbox;
use observed::Observed;
use wake::SessionWakes;

/// How often unsettled deliveries are checked while any exist.
const SETTLE_EVERY: Duration = Duration::from_secs(1);

pub struct Federation {
    hello: Hello,
    roster: Arc<roster::Roster>,
    inbox: Arc<Inbox<SessionWakes>>,
    observed: Observed,
    outbox: Mutex<Option<mpsc::UnboundedReceiver<Outgoing>>>,
}

impl Federation {
    /// Open this daemon's federation state, recover unsettled deliveries and
    /// start routing outgoing remote messages to the returned handle.
    pub(in crate::server) fn open(
        home: &Path,
        handles: &crate::server::ServerHandles,
        swarm: crate::server::live_turn::LiveTurnSwarmContext,
        stop_hosted: roster::HostedStop,
    ) -> Result<Arc<Self>> {
        let dir = home.join("federation");
        let boot = next_boot(&dir.join("boot"))?;
        let roster = roster::Roster::new(dir.clone());
        let inbox = Arc::new(Inbox::open(
            dir.join("inbox"),
            dir.join("links"),
            SessionWakes {
                sessions: Arc::clone(&handles.sessions),
                swarm,
            },
        )?);
        roster::start(&roster, handles, stop_hosted);
        tokio::spawn(settle_forever(Arc::clone(&inbox)));
        Ok(Arc::new(Self {
            hello: Hello::new(boot),
            roster,
            inbox,
            observed: Observed::new(dir.join("observed")),
            outbox: Mutex::new(Some(send::open_outbox())),
        }))
    }

    pub fn hello(&self) -> Hello {
        self.hello.clone()
    }

    pub fn roster_bindings(&self) -> Vec<(DaemonId, SeatBinding)> {
        self.roster.subscriptions()
    }

    pub fn roster_resume_cursor(&self, peer: DaemonId, binding: &SeatBinding) -> Option<Cursor> {
        self.roster.cursor(peer, binding)
    }

    pub fn observe_roster(
        &self,
        peer: DaemonId,
        binding: &SeatBinding,
        reply: RosterReply,
        path: roster::PathKind,
    ) -> Result<bool> {
        self.roster.ingest(peer, binding, reply, path)
    }

    pub fn stream_roster(
        &self,
        peer: DaemonId,
        binding: &SeatBinding,
        after: Cursor,
    ) -> Result<(Vec<SeatEvent>, broadcast::Receiver<SeatEvent>), Refusal> {
        self.roster.hosted_events(peer, binding, after)
    }

    pub fn roster_head(&self, peer: DaemonId, binding: &SeatBinding) -> Result<Cursor, Refusal> {
        self.roster
            .hosted_event(peer, binding)
            .map(|event| event.map_or(Cursor(0), |event| event.cursor))
    }

    /// Answer one request from an authenticated `daemon` peer. `Subscribe` is
    /// a stream, served through [`Self::events_after`].
    pub fn handle(&self, peer: DaemonId, request: Request) -> Reply {
        match request {
            Request::Hello(_) => Reply::Hello(self.hello()),
            Request::Command(command) => self.inbox.command(peer, command),
            Request::GetReceipt { op } => self.inbox.receipt(peer, op),
            Request::Roster(request) => self.roster.handle(peer, request),
            Request::Subscribe { .. } => Reply::Refused(Refusal::new(
                RefusalKind::Unsupported,
                "subscribe opens an event stream",
            )),
        }
    }

    /// Events for `peer` after `after`, then a feed of every peer's new events.
    pub fn events_after(
        &self,
        peer: DaemonId,
        after: Cursor,
    ) -> (Vec<Event>, broadcast::Receiver<(DaemonId, Event)>) {
        self.inbox.events_after(peer, after)
    }

    /// Where this daemon's view of `receiver`'s events resumes.
    pub fn observed(&self, receiver: DaemonId) -> Cursor {
        self.observed.applied(receiver)
    }

    pub fn observe(&self, receiver: DaemonId, event: Event) {
        self.observed.apply(receiver, event);
    }

    /// The requests local sessions want carried to peers. Taken once by the
    /// network listener.
    pub fn take_outbox(&self) -> Option<mpsc::UnboundedReceiver<Outgoing>> {
        self.outbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

async fn settle_forever(inbox: Arc<Inbox<SessionWakes>>) {
    loop {
        let inbox = Arc::clone(&inbox);
        let pending = tokio::task::spawn_blocking(move || inbox.settle())
            .await
            .unwrap_or(1);
        let pause = if pending == 0 {
            SETTLE_EVERY * 5
        } else {
            SETTLE_EVERY
        };
        tokio::time::sleep(pause).await;
    }
}

/// Count daemon starts, persisted before the first command is accepted.
fn next_boot(path: &Path) -> Result<u64> {
    let boot = match std::fs::read_to_string(path) {
        Ok(text) => text
            .trim()
            .parse::<u64>()
            .with_context(|| format!("boot counter in {} is not a number", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    } + 1;
    crate::storage::write_bytes(path, boot.to_string().as_bytes())?;
    Ok(boot)
}
