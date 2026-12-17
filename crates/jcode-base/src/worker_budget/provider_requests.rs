use super::{Budget, Connection, TransactionBehavior, load, open, store};
use crate::session::Session;
use anyhow::{Context, Result, ensure};

#[derive(Debug, PartialEq, Eq)]
pub enum ProviderRequest {
    Allowed,
    Pending,
    Exhausted { used: u32, limit: u32 },
    Denied(String),
}

fn request_count(recorded: u64) -> u32 {
    u32::try_from(recorded).unwrap_or(u32::MAX)
}

impl Budget {
    pub(super) fn extend_provider_requests(&mut self, extra: u32) -> Result<()> {
        self.limits.requests = Some(
            self.limits
                .requests
                .and_then(|limit| limit.checked_add(extra))
                .context("invalid extension for the provider request limit")?,
        );
        self.request_denial = None;
        Ok(())
    }

    pub(super) fn used_provider_requests(&self) -> u32 {
        self.usage
            .requests
            .unwrap_or(0)
            .saturating_add(self.usage.delegated.requests)
    }

    pub(super) fn restore_provider_requests(&mut self, coordinator: &str) -> Result<()> {
        if self.limits.requests.is_some() && self.usage.requests.is_none() {
            let session = Session::load_startup_stub(coordinator)
                .context("cannot verify the coordinator's provider request usage")?;
            self.usage.requests = Some(request_count(session.spawn_usage().requests));
        }
        Ok(())
    }

    fn provider_request(&self, recorded: u64) -> ProviderRequest {
        let Some(limit) = self.limits.requests else {
            return ProviderRequest::Allowed;
        };
        let used = self
            .usage
            .requests
            .unwrap_or(0)
            .max(request_count(recorded))
            .saturating_add(self.usage.delegated.requests);
        if used < limit {
            ProviderRequest::Allowed
        } else if self.pending.is_some() {
            ProviderRequest::Pending
        } else if let Some(reason) = &self.request_denial {
            ProviderRequest::Denied(reason.clone())
        } else {
            ProviderRequest::Exhausted { used, limit }
        }
    }
}

pub(super) fn ensure_unmetered_coordinator(coordinator: &str) -> Result<()> {
    let session = Session::load_startup_stub(coordinator)
        .context("cannot verify the coordinator's provider request grant")?;
    ensure!(
        session
            .spawn_limits()
            .is_none_or(|limits| limits.requests.is_none()),
        "coordinator has a provider request limit without a native budget ledger"
    );
    Ok(())
}

pub fn reserve_provider_request(worker: &str, recorded: u64) -> Result<ProviderRequest> {
    let mut db = open(false)?.context("worker budget ledger unavailable")?;
    let budget = load(&db, worker)?.context("worker provider request budget unavailable")?;
    let admission = budget.provider_request(recorded);
    if admission != ProviderRequest::Allowed
        && budget
            .usage
            .requests
            .is_some_and(|used| used >= request_count(recorded))
    {
        return Ok(admission);
    }
    reserve_in(&mut db, worker, recorded)
}

pub(super) fn reserve_in(
    db: &mut Connection,
    worker: &str,
    recorded: u64,
) -> Result<ProviderRequest> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut budget = load(&tx, worker)?.context("worker provider request budget unavailable")?;
    let admission = budget.provider_request(recorded);
    if let Some(limit) = budget.limits.requests {
        let requests = Some(
            budget
                .usage
                .requests
                .unwrap_or(0)
                .max(request_count(recorded))
                .saturating_add(u32::from(admission == ProviderRequest::Allowed)),
        );
        if budget.usage.requests != requests {
            budget.usage.requests = requests;
            let used = budget.used_provider_requests();
            let changed =
                used >= limit && budget.record_hit("requests", u64::from(used), u64::from(limit));
            store(&tx, worker, &budget)?;
            tx.commit()?;
            super::exhaustion::committed(changed);
        }
    }
    Ok(admission)
}
