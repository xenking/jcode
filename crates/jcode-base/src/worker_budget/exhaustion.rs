use super::*;
use tokio::sync::Notify;

static CHANGED: Notify = Notify::const_new();

#[derive(Debug, Serialize, Deserialize)]
pub struct LimitHit {
    pub id: String,
    pub resource: String,
    pub used: u64,
    pub limit: u64,
    delivered: bool,
}

impl Budget {
    pub(super) fn record_hit(&mut self, resource: &str, used: u64, limit: u64) -> bool {
        if self
            .hits
            .iter()
            .any(|h| h.resource == resource && h.limit == limit)
        {
            return false;
        }
        self.hits.retain(|h| h.resource != resource);
        self.hits.push(LimitHit {
            id: crate::id::new_id("budget_hit"),
            resource: resource.into(),
            used,
            limit,
            delivered: false,
        });
        true
    }

    pub(super) fn record_hits(&mut self, now: i64) -> bool {
        let mut changed = false;
        for (resource, used, cap) in self.measurements(now) {
            if let Some(limit) = cap
                && used >= limit
            {
                changed |= self.record_hit(resource, used, limit);
            }
        }
        changed
    }

    pub(super) fn discard_obsolete_hits(&mut self) {
        self.hits.retain(|hit| match hit.resource.as_str() {
            "tool_calls" => self.limits.tool_calls == Some(hit.limit),
            "runtime_secs" => self.limits.runtime_secs == Some(hit.limit),
            "requests" => self.limits.requests.map(u64::from) == Some(hit.limit),
            _ => true,
        });
    }
}

pub(super) fn committed(changed: bool) {
    if changed {
        CHANGED.notify_one();
    }
}

pub async fn limit_reached() {
    CHANGED.notified().await;
}

pub fn record_session_limit(worker: &str, resource: &str, used: u64, limit: u64) -> Result<()> {
    let Some(mut db) = open(false)? else {
        return Ok(());
    };
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(mut budget) = load(&tx, worker)? else {
        return Ok(());
    };
    if budget.record_hit(resource, used, limit) {
        store(&tx, worker, &budget)?;
        tx.commit()?;
        committed(true);
    }
    Ok(())
}

pub fn pending_limit_hits() -> Result<Vec<(String, LimitHit)>> {
    let Some(db) = open(false)? else {
        return Ok(Vec::new());
    };
    let mut query = db.prepare(
        "SELECT session, hit.value FROM worker_budgets, json_each(state, '$.hits') AS hit
         WHERE json_extract(hit.value, '$.delivered') = 0",
    )?;
    let mut pending = Vec::new();
    for row in query.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (worker, hit) = row?;
        pending.push((worker, serde_json::from_str(&hit)?));
    }
    Ok(pending)
}

pub fn acknowledge_hit(worker: &str, hit: &LimitHit) -> Result<()> {
    let Some(mut db) = open(false)? else {
        return Ok(());
    };
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(mut budget) = load(&tx, worker)?
        && let Some(found) = budget.hits.iter_mut().find(|h| h.id == hit.id)
    {
        found.delivered = true;
        store(&tx, worker, &budget)?;
        tx.commit()?;
    }
    Ok(())
}
