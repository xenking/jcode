//! [`Wakes`] over the daemon's deferred-wake queue. A federated message rides
//! the same durable wake a cold local DM uses, keyed by its message ID: the
//! queue starts one turn when the session can take one, records the message
//! ID with the turn input, and skips a wake whose ID the transcript holds.

use anyhow::Result;
use jcode_federation_types::SessionKey;

use super::inbox::{Delivery, Progress, Wakes};
use crate::server::SessionAgents;
use crate::server::live_turn::{
    LiveTurnSwarmContext,
    deferred_wake::{defer_wake, has_receipt},
};

pub(super) struct SessionWakes {
    sessions: SessionAgents,
    swarm: LiveTurnSwarmContext,
    // A blocking settle must not outlive the governance store's writer lock.
    _governance_lease: Option<std::fs::File>,
}

impl SessionWakes {
    pub(super) fn new(sessions: SessionAgents, swarm: LiveTurnSwarmContext) -> Self {
        Self {
            sessions,
            swarm,
            _governance_lease: None,
        }
    }

    pub(super) fn with_governance_lease(mut self, lease: std::fs::File) -> Self {
        self._governance_lease = Some(lease);
        self
    }
}

impl Wakes for SessionWakes {
    /// Called on a blocking thread, so it may wait for the session index.
    fn session_exists(&self, session: &SessionKey) -> bool {
        let id = session.as_str();
        if crate::turn_activity::session_is_stopped(id) {
            return false;
        }
        let saved = crate::session::session_path(id)
            .and_then(|path| Ok(path.try_exists()?))
            .unwrap_or(false);
        saved || tokio::runtime::Handle::current().block_on(self.sessions.contains(id))
    }

    #[cfg(feature = "federation-blobs")]
    fn working_dir(&self, session: &SessionKey) -> Result<std::path::PathBuf> {
        use anyhow::Context as _;
        crate::session::Session::load(session.as_str())?
            .working_dir()
            .map(std::path::PathBuf::from)
            .context("the receiving session has no working directory")
    }

    fn wake(&self, delivery: &Delivery) -> Result<()> {
        if crate::wake_store::wake_path(delivery.message.as_str())?.try_exists()? {
            return Ok(());
        }
        defer_wake(
            delivery.session.as_str(),
            delivery.input.clone(),
            &self.sessions,
            self.swarm.clone(),
            Some(delivery.message.as_str().to_owned()),
        )
    }

    fn progress(&self, delivery: &Delivery) -> Result<Progress> {
        let session = delivery.session.as_str();
        let id = delivery.message.as_str();
        let wake = crate::wake_store::wake_path(id)?;
        let exists = self.session_exists(&delivery.session);
        if exists && wake.try_exists()? {
            return Ok(Progress::Queued);
        }
        if crate::session::session_path(session)?.try_exists()?
            && has_receipt(crate::session::Session::load(session)?.iter_messages(), id)?
        {
            return Ok(Progress::Delivered);
        }
        // The queue retires a wake once the live transcript holds it, which
        // can be before the transcript is saved.
        let runtime = tokio::runtime::Handle::current();
        if let Some(agent) = runtime.block_on(self.sessions.get(session)) {
            let Ok(agent) = agent.try_lock() else {
                return Ok(Progress::Busy);
            };
            if has_receipt(agent.iter_messages(), id)? {
                return Ok(Progress::Delivered);
            }
        }
        if !exists {
            // Stopped or deleted: nothing will ever take this wake.
            crate::wake_store::remove(&wake)?;
            return Ok(Progress::Gone);
        }
        Ok(Progress::Missing)
    }
}
