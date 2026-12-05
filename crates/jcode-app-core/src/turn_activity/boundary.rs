use super::{ActivityRegistry, AdmissionGuard, NewTurnHold, Participant, SessionState};
use anyhow::{Result, ensure};
use std::collections::BTreeMap;

pub(super) struct Request {
    token: u64,
    initiator: Option<String>,
}

impl Request {
    pub(super) fn owns(&self, token: u64) -> bool {
        self.token == token
    }

    pub(super) fn parked<'a>(&self, session: &'a SessionState) -> Option<&'a [String]> {
        if session
            .participants
            .values()
            .any(|participant| matches!(participant, Participant::Tool { .. }))
        {
            return None;
        }
        session
            .participants
            .values()
            .find_map(|participant| match participant {
                Participant::Boundary { drain, unstarted } if *drain == self.token => {
                    Some(unstarted.as_slice())
                }
                _ => None,
            })
    }
}

/// Owns the current request until exec or deferral. Dropping it releases the
/// original futures rather than starting replacement turns in the old image.
pub(crate) struct BoundaryDrain {
    registry: ActivityRegistry,
    token: u64,
    _hold: NewTurnHold,
}

impl ActivityRegistry {
    pub(crate) fn begin_boundary_drain(&self, initiator: Option<&str>) -> Result<BoundaryDrain> {
        let mut state = self.lock();
        ensure!(
            state.boundary().is_none(),
            "a boundary drain is already active"
        );
        let token = state.start_hold(None, None)?;
        state.set_boundary(Some(Request {
            token,
            initiator: initiator.map(str::to_owned),
        }));
        Ok(BoundaryDrain {
            registry: self.clone(),
            token,
            _hold: NewTurnHold {
                registry: self.clone(),
                token,
            },
        })
    }

    pub(crate) fn boundary_request(&self, session: &str) -> Option<u64> {
        let state = self.lock();
        let drain = state.boundary()?;
        (drain.initiator.as_deref() != Some(session)).then_some(drain.token)
    }

    pub(crate) fn park_boundary(
        &self,
        session: &str,
        drain: u64,
        unstarted: Vec<String>,
    ) -> Option<AdmissionGuard> {
        let mut state = self.lock();
        if state.boundary()?.token != drain {
            return None;
        }
        Some(self.insert(
            &mut state,
            session,
            Participant::Boundary { drain, unstarted },
        ))
    }

    pub(crate) async fn boundary_released(&self, session: &str, token: u64) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.boundary_request(session) != Some(token) {
                return;
            }
            changed.await;
        }
    }
}

impl BoundaryDrain {
    pub(crate) fn parked_turns(&self) -> BTreeMap<String, Vec<String>> {
        let state = self.registry.lock();
        let Some(request) = state
            .boundary()
            .filter(|request| request.token == self.token)
        else {
            return BTreeMap::new();
        };
        state
            .sessions
            .iter()
            .filter_map(|(id, session)| {
                request
                    .parked(session)
                    .map(|unstarted| (id.clone(), unstarted.to_vec()))
            })
            .collect()
    }
}

impl Drop for BoundaryDrain {
    fn drop(&mut self) {
        let mut state = self.registry.lock();
        if state
            .boundary()
            .is_some_and(|request| request.token == self.token)
        {
            state.set_boundary(None);
            state.next();
            self.registry.changed.notify_waiters();
        }
    }
}
