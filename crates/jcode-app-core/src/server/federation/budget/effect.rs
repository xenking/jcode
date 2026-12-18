use std::{
    future::Future,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use jcode_federation_types::budget::Envelope;

use super::{
    journal::{self, Admission, DebitId},
    store::Store,
};

pub(crate) enum Effect {
    ProviderRequest,
    ToolCall,
}

pub(crate) fn has_binding(session: &str) -> Result<bool> {
    journal::is_bound(&Store::new(&crate::storage::jcode_dir()?), session)
}

impl Effect {
    pub(crate) async fn admit(self, session: &str) -> Result<Option<Permit>> {
        let store = Store::new(&crate::storage::jcode_dir()?);
        if !store.exists()? {
            return Ok(None);
        }
        let amount = match self {
            Self::ProviderRequest => Envelope::REQUEST,
            Self::ToolCall => Envelope::TOOL_CALL,
        };
        let mut parked = false;
        let mut waiting: Option<jcode_federation_types::OpId> = None;
        loop {
            if !crate::server::harness_listener::federation::spawn::lease_live(session) {
                if !parked {
                    log_phase("lease-parked", session);
                    parked = true;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
                continue;
            }
            let db = store.clone();
            let worker = session.to_owned();
            let mut wait = waiting;
            let (admitted, updated) = tokio::task::spawn_blocking(move || {
                db.recover_once(|| journal::recover(&db))?;
                let admission = journal::admit_effect(&db, &worker, amount, &mut wait)?;
                let value = match admission {
                    Admission::Unbound => Some(None),
                    Admission::Parked => None,
                    Admission::Denied(reason) => {
                        anyhow::bail!("coordinator denied the budget extension: {reason}")
                    }
                    Admission::Debited(id) => Some(Some(Permit {
                        store: db,
                        id: Some(id),
                    })),
                };
                Ok::<_, anyhow::Error>((value, wait))
            })
            .await??;
            waiting = updated;
            if let Some(permit) = admitted {
                if parked {
                    log_phase("resumed", session);
                }
                #[cfg(debug_assertions)]
                if permit.is_some() {
                    super::admin::after_debit().await?;
                }
                return Ok(permit);
            }
            if !parked {
                log_phase("parked", session);
                parked = true;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    pub(crate) async fn provider(
        session: &str,
        cancelled: impl Future<Output = ()>,
    ) -> Result<Permit> {
        tokio::select! {
            biased;
            () = cancelled => anyhow::bail!("provider request cancelled before federated budget admission"),
            permit = Self::ProviderRequest.admit(session) => permit?.context("federated budget binding disappeared"),
        }
    }

    pub(crate) async fn tool(session: &str, reporting: bool, routed: bool) -> Result<ToolDispatch> {
        let permit = if reporting {
            None
        } else {
            ensure!(
                !routed || !has_binding(session)?,
                "third-host tool dispatch is not admitted for federated seats"
            );
            Self::ToolCall.admit(session).await?
        };
        Ok(ToolDispatch {
            start: Instant::now(),
            permit,
        })
    }
}

fn log_phase(phase: &str, session: &str) {
    crate::logging::event_info(
        "FEDERATION_BUDGET",
        vec![("phase", phase.to_owned()), ("session", session.to_owned())],
    );
}

pub(crate) struct ToolDispatch {
    start: Instant,
    permit: Option<Permit>,
}

impl ToolDispatch {
    pub(crate) fn started_at(&self) -> Instant {
        self.start
    }

    pub(crate) fn finish(self) -> u64 {
        let millis = self.start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        if let Some(permit) = self.permit {
            permit.finish(true);
        }
        millis
    }
}

/// Only a successful journal commit can produce this non-copyable permit.
/// Dropping the attempt consumes it as unknown, never as unused credit.
pub(crate) struct Permit {
    store: Store,
    id: Option<DebitId>,
}

impl Permit {
    pub(crate) fn finish(mut self, settled: bool) {
        self.close(settled);
    }

    fn close(&mut self, settled: bool) {
        if let Some(id) = self.id.take()
            && let Err(error) = self.store.commit(|db| journal::finish(db, id, settled))
        {
            crate::logging::warn(&format!(
                "federation budget debit left held for recovery: {error:#}"
            ));
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.close(false);
    }
}
