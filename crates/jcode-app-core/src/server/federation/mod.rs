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

mod budget;
mod inbox;
mod links;
mod observed;
mod presentation;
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
    inbox: Arc<Inbox<SessionWakes>>,
    budget: budget::Budget,
    commands: Mutex<()>,
    observed: Observed,
    outbox: Mutex<Option<mpsc::UnboundedReceiver<Outgoing>>>,
}

impl Federation {
    /// Open this daemon's federation state, recover unsettled deliveries and
    /// start routing outgoing remote messages to the returned handle.
    pub(in crate::server) fn open(
        home: &Path,
        sessions: crate::server::SessionAgents,
        swarm: crate::server::live_turn::LiveTurnSwarmContext,
    ) -> Result<Arc<Self>> {
        let dir = home.join("federation");
        let boot = next_boot(&dir.join("boot"))?;
        let inbox = Arc::new(Inbox::open(
            dir.join("inbox"),
            dir.join("links"),
            SessionWakes { sessions, swarm },
        )?);
        tokio::spawn(settle_forever(Arc::clone(&inbox)));
        Ok(Arc::new(Self {
            hello: Hello::new(boot),
            inbox,
            budget: budget::Budget::start(home)?,
            commands: Mutex::new(()),
            observed: Observed::new(dir.join("observed")),
            outbox: Mutex::new(Some(send::open_outbox())),
        }))
    }

    pub fn hello(&self) -> Hello {
        self.hello.clone()
    }

    /// Answer one request from an authenticated `daemon` peer. `Subscribe` is
    /// a stream, served through [`Self::events_after`].
    pub fn handle(&self, peer: DaemonId, request: Request) -> Reply {
        match request {
            Request::Hello(_) => Reply::Hello(self.hello()),
            Request::Command(command) => self.command(peer, command),
            Request::GetReceipt { op } => self.receipt(peer, op),
            Request::Subscribe { .. } => Reply::Refused(Refusal::new(
                RefusalKind::Unsupported,
                "subscribe opens an event stream",
            )),
        }
    }

    fn command(&self, peer: DaemonId, command: Command) -> Reply {
        // One OpId namespace across operation families. Each family commits
        // its own state and receipt in one write while this lock excludes a
        // competing claim of the same ID in another store.
        let _guard = self.commands.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(action) = budget::split(&command) {
            if matches!(self.inbox.receipt(peer, command.op), Reply::Receipt(_)) {
                return budget::op_conflict();
            }
            return self.budget.command(peer, command, action);
        }
        match self.budget.receipt(peer, command.op) {
            Ok(None) => self.inbox.command(peer, command),
            Ok(Some(_)) => budget::op_conflict(),
            Err(error) => budget::unavailable(error),
        }
    }

    fn receipt(&self, peer: DaemonId, op: OpId) -> Reply {
        let message = self.inbox.receipt(peer, op);
        if matches!(message, Reply::Receipt(_)) {
            return message;
        }
        match self.budget.receipt(peer, op) {
            Ok(Some(receipt)) => Reply::BudgetReceipt(receipt),
            Ok(None) => message,
            Err(error) => budget::unavailable(error),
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
