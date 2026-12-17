//! SQLite state for approval cards on both sides of a federation link.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Result;
use jcode_federation_types::{Command, DaemonId, OpId, approval::ApprovalReceipt};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};

#[derive(Clone)]
pub(super) struct Store(PathBuf);

impl Store {
    pub(super) fn new(home: &Path) -> Self {
        Self(home.join("federation").join("approvals.sqlite3"))
    }

    pub(super) fn exists(&self) -> Result<bool> {
        Ok(self.0.try_exists()?)
    }

    #[cfg(unix)]
    fn secret_permissions(path: &Path) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(())
    }

    #[cfg(not(unix))]
    fn secret_permissions(_path: &Path) -> Result<()> {
        Ok(())
    }

    fn harden(&self) -> Result<()> {
        for suffix in ["", "-wal", "-shm"] {
            let path = if suffix.is_empty() {
                self.0.clone()
            } else {
                let mut name = self.0.as_os_str().to_owned();
                name.push(suffix);
                PathBuf::from(name)
            };
            if path.try_exists()? {
                Self::secret_permissions(&path)?;
            }
        }
        Ok(())
    }

    pub(super) fn initialize(&self) -> Result<()> {
        if let Some(parent) = self.0.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if !self.0.try_exists()? {
            let mut options = std::fs::OpenOptions::new();
            options.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options.open(&self.0)?;
        }
        Self::secret_permissions(&self.0)?;
        let db = Connection::open(&self.0)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS requests (
                approval TEXT PRIMARY KEY, seat TEXT NOT NULL, attempt INTEGER NOT NULL,
                peer TEXT NOT NULL, class TEXT NOT NULL, digest TEXT NOT NULL,
                op TEXT NOT NULL, request TEXT NOT NULL,
                state TEXT NOT NULL CHECK(state IN ('parked','decided','cancelled')),
                decision TEXT, decision_op TEXT, redeemed INTEGER NOT NULL DEFAULT 0,
                effect TEXT, effect_done INTEGER NOT NULL DEFAULT 0,
                report TEXT, created_ms INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS pending (
                approval TEXT PRIMARY KEY, peer TEXT NOT NULL, seat TEXT NOT NULL,
                attempt INTEGER NOT NULL, class TEXT NOT NULL, digest TEXT NOT NULL,
                request TEXT NOT NULL,
                status TEXT NOT NULL CHECK(status IN ('pending','answered','withdrawn','timed_out')),
                status_note TEXT, deadline_ms INTEGER, created_ms INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS receipts (
                peer TEXT NOT NULL, op TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY(peer, op)
             );
             CREATE TABLE IF NOT EXISTS outbox (
                job TEXT NOT NULL UNIQUE, peer TEXT NOT NULL, op TEXT NOT NULL UNIQUE,
                body TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
                retry_after_ms INTEGER NOT NULL DEFAULT 0, rejection TEXT
             );",
        )?;
        drop(db);
        self.harden()
    }

    pub(super) fn connect(&self) -> Result<Connection> {
        let db = Connection::open_with_flags(&self.0, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")?;
        self.harden()?;
        Ok(db)
    }

    pub(super) fn commit<T>(
        &self,
        change: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        immediate(&mut self.connect()?, change)
    }
}

pub(super) fn immediate<T>(
    db: &mut Connection,
    change: impl FnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<T> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let result = change(&tx)?;
    tx.commit()?;
    Ok(result)
}

pub(super) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub(super) fn fresh_id() -> OpId {
    OpId::from_bytes(uuid::Uuid::new_v4().into_bytes())
}

pub(super) fn receipt(
    db: &Connection,
    peer: DaemonId,
    op: OpId,
) -> Result<Option<ApprovalReceipt>> {
    let body: Option<String> = db
        .query_row(
            "SELECT body FROM receipts WHERE peer=?1 AND op=?2",
            params![peer.to_string(), op.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    body.map(|body| Ok(serde_json::from_str(&body)?))
        .transpose()
}

pub(super) fn save_receipt(
    db: &Connection,
    peer: DaemonId,
    receipt: &ApprovalReceipt,
) -> Result<()> {
    db.execute(
        "INSERT INTO receipts(peer,op,body) VALUES(?1,?2,?3)",
        params![
            peer.to_string(),
            receipt.receipt.op.to_string(),
            serde_json::to_string(receipt)?
        ],
    )?;
    Ok(())
}

pub(super) fn enqueue(
    db: &Connection,
    job: &str,
    peer: DaemonId,
    op: OpId,
    body: &Command,
) -> Result<()> {
    db.execute(
        "INSERT INTO outbox(job,peer,op,body) VALUES(?1,?2,?3,?4)
         ON CONFLICT(job) DO UPDATE SET
             op=excluded.op,body=excluded.body,attempts=0,retry_after_ms=0,rejection=NULL",
        params![
            job,
            peer.to_string(),
            op.to_string(),
            serde_json::to_string(body)?
        ],
    )?;
    Ok(())
}
