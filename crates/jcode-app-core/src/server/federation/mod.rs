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

mod approvals;
#[cfg(feature = "federation-blobs")]
pub mod blobs;
pub(crate) mod budget;
pub mod governance;
mod inbox;
mod links;
mod observed;
pub mod offers;
mod presentation;
mod request;
pub mod roster;
mod send;
pub mod spawn;
#[cfg(test)]
mod tests;
mod wake;

use std::{
    path::Path,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use anyhow::{Context, Result};
#[cfg(debug_assertions)]
pub use approvals::fixture::approval_test;
pub(crate) use approvals::{
    raise_remote_approval, restored_remote_approval, route_for_ask as approval_route_for_ask,
    withdraw_remote_approval,
};
#[cfg(debug_assertions)]
pub use budget::budget_test;
#[cfg(test)]
pub(crate) use budget::register_bound_session;
pub(crate) use budget::{
    Effect as BudgetEffect, Permit as BudgetPermit, has_binding as has_budget_binding,
};
pub use jcode_federation_types as wire;
use jcode_federation_types::{
    Command, Cursor, DaemonId, Event, Hello, OpId, Refusal, RefusalKind, Reply, Request,
    roster::{RosterReply, SeatBinding, SeatEvent},
};
pub use links::{Link, Links, RemoteAddress};
pub use request::Outgoing;
pub(in crate::server) use send::{
    DirectSend, linked_target, send_direct_message, send_direct_text_message_with_op,
};
use tokio::sync::{broadcast, mpsc};

use inbox::Inbox;
use observed::Observed;
use request::Outbox;
use wake::SessionWakes;

/// How often unsettled deliveries are checked while any exist.
const SETTLE_EVERY: Duration = Duration::from_secs(1);

pub struct Federation {
    hello: Hello,
    roster: Arc<roster::Roster>,
    governance: Option<Arc<governance::Governance>>,
    inbox: Arc<Inbox<SessionWakes>>,
    budget: Arc<budget::Budget>,
    approvals: Arc<approvals::Approvals>,
    #[allow(dead_code)]
    spawn: Arc<spawn::Spawn>,
    observed: Observed,
    offers: Arc<offers::Offers>,
    outbox: Mutex<Option<mpsc::UnboundedReceiver<Outgoing>>>,
    #[cfg(feature = "federation-blobs")]
    blobs: Arc<blobs::BlobStore>,
}

impl Federation {
    /// Open this daemon's federation state, recover unsettled deliveries and
    /// start routing outgoing remote messages to the returned handle.
    pub(in crate::server) fn open(
        home: &Path,
        handles: &crate::server::ServerHandles,
        swarm: crate::server::live_turn::LiveTurnSwarmContext,
        governance: Option<Arc<governance::Governance>>,
        stop_hosted: roster::HostedStop,
    ) -> Result<Arc<Self>> {
        let dir = home.join("federation");
        let boot = next_boot(&dir.join("boot"))?;
        let roster = roster::Roster::new(dir.clone());
        let inbox = Inbox::open(
            dir.join("inbox"),
            dir.join("links"),
            SessionWakes::new(Arc::clone(&handles.sessions), swarm),
        )?
        .with_roster(Arc::clone(&roster));
        #[cfg(feature = "federation-blobs")]
        let blobs = Arc::new(blobs::BlobStore::open(&dir.join("blobs"))?);
        let (outbox, outgoing) = Outbox::channel();
        let budget = Arc::new(budget::Budget::start(home, outbox.clone())?);
        budget::start_loops(home, handles.clone());
        let offers =
            offers::Offers::start(Arc::clone(&handles.provider), Arc::clone(&handles.mcp_pool));
        let approvals = approvals::Approvals::start(home, outbox.clone())?;
        let spawn = spawn::Spawn::start(
            home,
            handles,
            Arc::clone(&roster),
            outbox.clone(),
            Arc::clone(&offers),
        )?;
        let inbox = Arc::new(inbox.with_budget(Arc::clone(&budget)));
        roster::start(&roster, handles, stop_hosted, outbox.clone());
        tokio::spawn(settle_forever(Arc::clone(&inbox)));
        #[cfg(feature = "federation-blobs")]
        tokio::spawn(reap_blobs(Arc::clone(&blobs)));
        send::register(
            outbox,
            #[cfg(feature = "federation-blobs")]
            Arc::clone(&blobs),
        );
        Ok(Arc::new(Self {
            hello: Hello::new(boot),
            roster,
            governance,
            inbox,
            budget,
            approvals,
            spawn,
            observed: Observed::new(dir.join("observed")),
            offers,
            outbox: Mutex::new(Some(outgoing)),
            #[cfg(feature = "federation-blobs")]
            blobs,
        }))
    }

    #[cfg(feature = "federation-blobs")]
    pub fn blob_store(&self) -> Arc<blobs::BlobStore> {
        self.blobs.clone()
    }

    #[cfg(feature = "federation-blobs")]
    pub async fn receive_attached<F>(
        &self,
        peer: DaemonId,
        command: wire::Command,
        attempt: blobs::AttachmentAttempt,
        limits: impl std::future::Future<Output = Result<wire::blob::TransferLimits>>,
        pull: impl FnMut(wire::AttachmentOffer) -> F,
    ) -> Reply
    where
        F: std::future::Future<Output = Result<blobs::VerifiedBlob>>,
    {
        blobs::dm::receive(
            self.inbox.clone(),
            self.blobs.clone(),
            peer,
            command,
            attempt,
            limits,
            pull,
        )
        .await
    }

    pub fn hello(&self) -> Hello {
        self.hello.clone()
    }

    /// Called by the iroh listener once its endpoint identity is known.
    pub fn set_self_daemon(&self, daemon: DaemonId) {
        spawn::set_self_daemon(daemon);
    }

    pub fn governance(&self) -> Option<Arc<governance::Governance>> {
        self.governance.clone()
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
            Request::Command(command) => self.command(peer, command),
            Request::GetReceipt { op } => self.receipt(peer, op),
            Request::Roster(wire::roster::RosterRequest::Stop(stop)) => {
                self.inbox.claim_roster_stop(peer, stop.op, || {
                    self.roster
                        .handle(peer, wire::roster::RosterRequest::Stop(stop))
                })
            }
            Request::Roster(request) => self.roster.handle(peer, request),
            Request::Spawn(command) => Reply::Spawn(self.spawn_handle(peer, command)),
            Request::SpawnLease(challenge) => spawn::handle_lease(peer, challenge),
            Request::DescribeOffers => match self.offers.describe() {
                Ok(table) => Reply::Offers(Box::new(table)),
                Err(refusal) => Reply::Refused(Refusal::new(
                    RefusalKind::Unavailable,
                    refusal.detail.to_string(),
                )),
            },
            Request::Resolve(request) => Reply::Resolve(Box::new(self.offers.confirm(*request))),
            Request::Subscribe { .. } => Reply::Refused(Refusal::new(
                RefusalKind::Unsupported,
                "subscribe opens an event stream",
            )),
        }
    }

    fn command(&self, peer: DaemonId, command: Command) -> Reply {
        if let Some(action) = budget::split(&command) {
            return self.inbox.apply_budget(peer, command.op, || {
                self.budget.command(peer, command, action)
            });
        }
        if let Some(action) = approvals::split(&command) {
            return self.inbox.apply_budget(peer, command.op, || {
                self.approvals.command(peer, command, action)
            });
        }
        self.inbox.command(peer, command)
    }

    fn receipt(&self, peer: DaemonId, op: OpId) -> Reply {
        let message = self.inbox.receipt(peer, op);
        if matches!(message, Reply::Receipt(_)) {
            return message;
        }
        match self.budget.receipt(peer, op) {
            Ok(Some(receipt)) => return Reply::BudgetReceipt(receipt),
            Ok(None) => {}
            Err(error) => return budget::unavailable(error),
        }
        match self.approvals.receipt(peer, op) {
            Ok(Some(receipt)) => return Reply::ApprovalReceipt(receipt),
            Ok(None) => {}
            Err(error) => {
                crate::logging::warn(&format!(
                    "federation approval receipt unavailable: {error:#}"
                ));
                return Reply::Refused(Refusal::new(
                    RefusalKind::Unavailable,
                    "the receiver could not read the receipt",
                ));
            }
        }
        spawn::receipt(peer, op).unwrap_or(message)
    }

    fn spawn_handle(
        &self,
        peer: DaemonId,
        command: jcode_federation_types::spawn::SpawnCommand,
    ) -> jcode_federation_types::spawn::SpawnReply {
        spawn::handle(peer, command)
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

#[cfg(feature = "federation-blobs")]
async fn reap_blobs(store: Arc<blobs::BlobStore>) {
    loop {
        let store = Arc::clone(&store);
        match tokio::task::spawn_blocking(move || store.reap()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => crate::logging::warn(&format!("federation blob expiry: {error:#}")),
            Err(error) => crate::logging::warn(&format!("federation blob expiry task: {error:#}")),
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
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
