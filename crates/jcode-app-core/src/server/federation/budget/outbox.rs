use std::time::Duration;

use anyhow::{Context, Result};
use jcode_federation_types::{
    Command, DaemonId, Digest, OpId, Operation, Refusal, RefusalKind, Reply, Request,
    budget::{BudgetOperation, CreditId},
};
use rusqlite::{Connection, params};

use super::{Outbox, store::Store};

const MAX_BACKOFF_MS: i64 = 32_000;

enum Delivery {
    Accepted,
    Rejected(String),
}

pub(super) fn fresh_id() -> OpId {
    OpId::from_bytes(uuid::Uuid::new_v4().into_bytes())
}

pub(super) fn enqueue(
    db: &Connection,
    job: &str,
    peer: DaemonId,
    op: OpId,
    body: BudgetOperation,
) -> Result<()> {
    let command = Command {
        op,
        body: Operation::Budget(body),
        pull_timeout_ms: None,
    };
    db.execute(
        "INSERT INTO outbox(job,peer,op,body) VALUES(?1,?2,?3,?4)
         ON CONFLICT(job) DO UPDATE SET
             op=excluded.op,body=excluded.body,attempts=0,retry_after_ms=0,rejection=NULL",
        params![
            job,
            peer.to_string(),
            op.to_string(),
            serde_json::to_string(&command)?
        ],
    )?;
    Ok(())
}

fn pending(store: &Store) -> Result<Vec<(DaemonId, Command)>> {
    if !store.exists()? {
        return Ok(Vec::new());
    }
    due(&store.connect()?, now_ms())
}

#[cfg(test)]
pub(super) fn pending_for_test(store: &Store) -> Result<Vec<(DaemonId, Command)>> {
    if !store.exists()? {
        return Ok(Vec::new());
    }
    due(&store.connect()?, 0)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn due(db: &Connection, now: i64) -> Result<Vec<(DaemonId, Command)>> {
    // This clock schedules delivery only. The upper bound handles a backwards
    // local clock jump. Neither time nor refusal releases a reservation.
    let mut query = db.prepare(
        "SELECT peer,body FROM outbox WHERE rejection IS NULL
         AND (retry_after_ms <= ?1 OR retry_after_ms > ?2)
         ORDER BY retry_after_ms,rowid LIMIT 32",
    )?;
    query
        .query_map(params![now, now.saturating_add(MAX_BACKOFF_MS)], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .map(|row| {
            let (peer, body) = row?;
            Ok((peer.parse()?, serde_json::from_str(&body)?))
        })
        .collect()
}

pub(super) async fn deliver_forever(store: Store, requests: Outbox) {
    loop {
        if let Err(error) = deliver_batch(&store, &requests).await {
            crate::logging::warn(&format!("federation budget outbox: {error:#}"));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn deliver_batch(store: &Store, requests: &Outbox) -> Result<()> {
    let db = store.clone();
    let pending = tokio::task::spawn_blocking(move || pending(&db)).await??;
    let outcomes =
        futures::future::join_all(pending.into_iter().map(|(peer, command)| async move {
            let op = command.op;
            let outcome = deliver(requests, peer, command).await;
            (peer, op, outcome)
        }))
        .await;
    if outcomes.is_empty() {
        return Ok(());
    }
    let db = store.clone();
    let releases = tokio::task::spawn_blocking(move || {
        db.commit(|tx| {
            let now = now_ms();
            let mut releases = Vec::new();
            for (peer, op, outcome) in outcomes {
                if let Some(credit) = record_delivery(tx, peer, op, outcome, now)? {
                    releases.push(credit);
                }
            }
            Ok(releases)
        })
    })
    .await??;
    for credit in releases {
        if let Err(error) = jcode_base::worker_budget::release_remote_charge(&credit.0.to_string())
        {
            crate::logging::warn(&format!(
                "federation budget refused credit native release: {error:#}"
            ));
        }
    }
    Ok(())
}

fn record_delivery(
    db: &Connection,
    peer: DaemonId,
    op: OpId,
    outcome: Result<Delivery>,
    now: i64,
) -> Result<Option<CreditId>> {
    match outcome {
        Ok(Delivery::Accepted) => {
            db.execute("DELETE FROM outbox WHERE op=?1", [op.to_string()])?;
        }
        Ok(Delivery::Rejected(reason)) => {
            if db.execute(
                "UPDATE outbox SET rejection=?2 WHERE op=?1",
                params![op.to_string(), reason],
            )? == 1
            {
                crate::logging::warn(&format!(
                    "federation budget {op} to {peer} permanently refused: {reason}"
                ));
                return super::extensions::handle_rejected_command(db, op, &reason);
            }
        }
        Err(error) => {
            crate::logging::debug(&format!(
                "federation budget {op} to {peer} will retry: {error:#}"
            ));
            db.execute(
                "UPDATE outbox SET attempts=min(attempts+1,6),retry_after_ms=?2+(500 << attempts) WHERE op=?1",
                params![op.to_string(), now],
            )?;
        }
    }
    Ok(None)
}

#[cfg(test)]
pub(super) fn reject_for_test(store: &Store, peer: DaemonId, op: OpId, reason: &str) -> Result<()> {
    let released = store
        .commit(|db| record_delivery(db, peer, op, Ok(Delivery::Rejected(reason.to_owned())), 1))?;
    if let Some(credit) = released {
        jcode_base::worker_budget::release_remote_charge(&credit.0.to_string())?;
    }
    Ok(())
}

async fn deliver(requests: &Outbox, peer: DaemonId, command: Command) -> Result<Delivery> {
    let payload = command.body.digest()?;
    let op = command.op;
    let reply = requests
        .request(
            peer,
            Request::Command(command),
            tokio::time::Instant::now() + Duration::from_secs(20),
        )
        .await
        .context("budget command did not receive a reply")?;
    classify_reply(reply, op, payload)
}

fn classify_reply(reply: Reply, op: OpId, payload: Digest) -> Result<Delivery> {
    match reply {
        Reply::BudgetReceipt(receipt)
            if receipt.receipt.op == op && receipt.receipt.payload == payload =>
        {
            Ok(Delivery::Accepted)
        }
        Reply::BudgetReceipt(_) => Ok(Delivery::Rejected("mismatched budget receipt".into())),
        Reply::Refused(Refusal {
            kind: RefusalKind::Unavailable,
            detail,
        }) => anyhow::bail!("budget unavailable: {detail}"),
        Reply::Refused(r) => Ok(Delivery::Rejected(format!("{:?}: {}", r.kind, r.detail))),
        other => Ok(Delivery::Rejected(format!("unexpected reply: {other:?}"))),
    }
}

#[cfg(test)]
#[path = "outbox_tests.rs"]
mod tests;
