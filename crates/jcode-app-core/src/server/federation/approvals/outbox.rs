//! Retrying delivery of approval operations: `RequestApproval` from W,
//! `ApplyDecision` and outcome reports from R. One durable row per job.

use std::time::Duration;

use anyhow::{Context, Result};
use jcode_federation_types::{
    Command, DaemonId, Digest, OpId, RefusalKind, Reply, Request, approval::ApprovalReceipt,
};
use rusqlite::{Connection, params};

use super::super::request::Outbox;
use super::Approvals;
use super::store;

const MAX_BACKOFF_MS: i64 = 32_000;

pub(super) enum Delivery {
    Accepted,
    Rejected(String),
}

pub(super) fn due(db: &Connection, now: i64) -> Result<Vec<(String, DaemonId, OpId, Command)>> {
    let mut query = db.prepare(
        "SELECT job,peer,body FROM outbox WHERE rejection IS NULL
         AND (retry_after_ms <= ?1 OR retry_after_ms > ?2)
         ORDER BY retry_after_ms,rowid LIMIT 32",
    )?;
    query
        .query_map(params![now, now.saturating_add(MAX_BACKOFF_MS)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .map(|row| {
            let (job, peer, body) = row?;
            let peer: DaemonId = peer.parse()?;
            let command: Command = serde_json::from_str(&body)?;
            let op = command.op;
            Ok((job, peer, op, command))
        })
        .collect::<Result<Vec<_>>>()
}

pub(super) fn record(
    db: &Connection,
    peer: DaemonId,
    op: OpId,
    outcome: Result<Delivery>,
    now: i64,
) -> Result<Option<String>> {
    match outcome {
        Ok(Delivery::Accepted) => {
            db.execute("DELETE FROM outbox WHERE op=?1", [op.to_string()])?;
            Ok(None)
        }
        Ok(Delivery::Rejected(reason)) => {
            let job: Option<String> = match db.query_row(
                "UPDATE outbox SET rejection=?2 WHERE op=?1 RETURNING job",
                params![op.to_string(), reason],
                |row| row.get(0),
            ) {
                Ok(job) => Some(job),
                Err(rusqlite::Error::QueryReturnedNoRows) => None,
                Err(error) => return Err(error.into()),
            };
            if let Some(job) = &job {
                crate::logging::warn(&format!(
                    "federation approval {job} to {peer} permanently refused: {reason}"
                ));
            }
            Ok(job.map(|job| format!("{job}\u{1f}{reason}")))
        }
        Err(error) => {
            crate::logging::debug(&format!(
                "federation approval {op} to {peer} will retry: {error:#}"
            ));
            db.execute(
                "UPDATE outbox SET attempts=min(attempts+1,6),retry_after_ms=?2+(500 << attempts) WHERE op=?1",
                params![op.to_string(), now],
            )?;
            Ok(None)
        }
    }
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
        .context("approval command did not receive a reply")?;
    classify_reply(reply, op, payload)
}

fn classify_reply(reply: Reply, op: OpId, payload: Digest) -> Result<Delivery> {
    match reply {
        Reply::ApprovalReceipt(ApprovalReceipt { receipt, .. })
            if receipt.op == op && receipt.payload == payload =>
        {
            Ok(Delivery::Accepted)
        }
        Reply::ApprovalReceipt(_) => Ok(Delivery::Rejected("mismatched approval receipt".into())),
        Reply::Refused(refusal) if refusal.kind == RefusalKind::Unavailable => {
            anyhow::bail!("approval unavailable: {}", refusal.detail)
        }
        Reply::Refused(refusal) => Ok(Delivery::Rejected(format!(
            "{:?}: {}",
            refusal.kind, refusal.detail
        ))),
        other => Ok(Delivery::Rejected(format!("unexpected reply: {other:?}"))),
    }
}

pub(super) async fn deliver_forever(approvals: std::sync::Weak<Approvals>) {
    loop {
        if let Some(approvals) = approvals.upgrade()
            && let Err(error) = approvals.deliver_batch().await
        {
            crate::logging::warn(&format!("federation approval outbox: {error:#}"));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

pub(super) async fn deliver_batch(approvals: &Approvals) -> Result<()> {
    let store = approvals.store.clone();
    let pending = tokio::task::spawn_blocking(move || {
        if !store.exists()? {
            return Ok(Vec::new());
        }
        due(&store.connect()?, store::now_ms())
    })
    .await??;
    // A job waits for earlier jobs of the same approval (request before
    // withdraw or decision), while unrelated approvals deliver concurrently so
    // one offline peer does not stall the rest of the outbox.
    let mut groups: std::collections::BTreeMap<String, Vec<(String, DaemonId, OpId, Command)>> =
        std::collections::BTreeMap::new();
    for (job, peer, op, command) in pending {
        let key = match job.split_once(':') {
            Some((_, approval)) => approval.to_owned(),
            None => job.clone(),
        };
        groups
            .entry(key)
            .or_default()
            .push((job, peer, op, command));
    }
    let outcomes: Vec<(DaemonId, OpId, Result<Delivery>)> =
        futures::future::join_all(groups.into_values().map(|group| async {
            let mut results = Vec::new();
            let mut waiting = false;
            for (_job, peer, op, command) in group {
                if waiting {
                    results.push((
                        peer,
                        op,
                        Err(anyhow::anyhow!(
                            "an earlier job for this approval is not accepted yet"
                        )),
                    ));
                    continue;
                }
                let outcome = deliver(&approvals.outbox, peer, command).await;
                let accepted = matches!(&outcome, Ok(Delivery::Accepted));
                results.push((peer, op, outcome));
                waiting = !accepted;
            }
            results
        }))
        .await
        .into_iter()
        .flatten()
        .collect();
    if outcomes.is_empty() {
        return Ok(());
    }
    let store = approvals.store.clone();
    let rejected = tokio::task::spawn_blocking(move || {
        store.commit(|db| {
            let now = store::now_ms();
            let mut rejected = Vec::new();
            for (peer, op, outcome) in outcomes {
                if let Some(entry) = record(db, peer, op, outcome, now)? {
                    rejected.push(entry);
                }
            }
            Ok(rejected)
        })
    })
    .await??;
    for entry in rejected {
        if let Some((job, reason)) = entry.split_once('\u{1f}') {
            approvals.on_rejected(job, reason);
        }
    }
    Ok(())
}
