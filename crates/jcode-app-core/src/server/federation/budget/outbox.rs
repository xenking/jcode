use std::time::Duration;

use anyhow::{Context, Result, ensure};
use jcode_federation_types::{
    Command, DaemonId, OpId, Operation, Reply, Request, budget::BudgetOperation,
};
use rusqlite::{Connection, params};

use super::store::Store;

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
    };
    db.execute(
        "INSERT INTO outbox(job,peer,op,body) VALUES(?1,?2,?3,?4)
         ON CONFLICT(job) DO UPDATE SET op=excluded.op,body=excluded.body,attempts=0",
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
    let db = store.connect()?;
    let mut query = db.prepare("SELECT peer,body FROM outbox ORDER BY attempts,rowid LIMIT 32")?;
    query
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .map(|row| {
            let (peer, body) = row?;
            Ok((peer.parse()?, serde_json::from_str(&body)?))
        })
        .collect()
}

pub(super) async fn deliver_forever(store: Store) {
    loop {
        if let Err(error) = deliver_batch(&store).await {
            crate::logging::warn(&format!("federation budget outbox: {error:#}"));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn deliver_batch(store: &Store) -> Result<()> {
    let db = store.clone();
    let pending = tokio::task::spawn_blocking(move || pending(&db)).await??;
    let outcomes =
        futures::future::join_all(pending.into_iter().map(|(peer, command)| async move {
            let op = command.op;
            let outcome = deliver(peer, command).await;
            (peer, op, outcome)
        }))
        .await;
    if outcomes.is_empty() {
        return Ok(());
    }
    let db = store.clone();
    tokio::task::spawn_blocking(move || {
        db.commit(|tx| {
            for (peer, op, outcome) in outcomes {
                match outcome {
                    Ok(()) => {
                        tx.execute("DELETE FROM outbox WHERE op=?1", [op.to_string()])?;
                    }
                    Err(error) => {
                        crate::logging::debug(&format!(
                            "federation budget {op} to {peer} will retry: {error:#}"
                        ));
                        tx.execute(
                            "UPDATE outbox SET attempts=attempts+1 WHERE op=?1",
                            [op.to_string()],
                        )?;
                    }
                }
            }
            Ok(())
        })
    })
    .await?
}

async fn deliver(peer: DaemonId, command: Command) -> Result<()> {
    let payload = command.body.digest()?;
    let op = command.op;
    let reply = tokio::time::timeout(
        Duration::from_secs(20),
        super::super::send::request(peer, Request::Command(command)),
    )
    .await
    .context("budget command timed out")??;
    ensure!(
        matches!(&reply, Reply::BudgetReceipt(r) if r.receipt.op == op && r.receipt.payload == payload),
        "expected a budget receipt, got {reply:?}"
    );
    Ok(())
}
