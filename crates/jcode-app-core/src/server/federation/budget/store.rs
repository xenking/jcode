use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::Duration,
};

use anyhow::Result;
use jcode_federation_types::{DaemonId, OpId, budget::BudgetReceipt};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};

use super::tree::BudgetTree;

static RECOVERED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

#[derive(Clone)]
pub(super) struct Store(PathBuf);

impl Store {
    pub(super) fn new(home: &Path) -> Self {
        Self(home.join("federation").join("budgets.sqlite3"))
    }

    pub(super) fn exists(&self) -> Result<bool> {
        Ok(self.0.try_exists()?)
    }

    pub(super) fn recover_once(&self, recover: impl FnOnce() -> Result<()>) -> Result<()> {
        let mut recovered = RECOVERED
            .lock()
            .map_err(|_| anyhow::anyhow!("budget recovery lock poisoned"))?;
        if !recovered.contains(&self.0) && self.exists()? {
            recover()?;
            recovered.insert(self.0.clone());
        }
        Ok(())
    }

    pub(super) fn initialize(&self) -> Result<()> {
        if let Some(parent) = self.0.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let db = Connection::open(&self.0)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS tree (id INTEGER PRIMARY KEY CHECK (id = 0), state TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS bindings (
                seat TEXT PRIMARY KEY, session TEXT UNIQUE NOT NULL, root TEXT NOT NULL,
                pending TEXT, denied TEXT
             );
             CREATE TABLE IF NOT EXISTS credits (
                id TEXT PRIMARY KEY, seat TEXT NOT NULL REFERENCES bindings(seat),
                amount TEXT NOT NULL, usage TEXT NOT NULL, sealed INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS credits_by_seat ON credits(seat) WHERE NOT sealed;
             CREATE TABLE IF NOT EXISTS debits (
                id INTEGER PRIMARY KEY, credit TEXT NOT NULL REFERENCES credits(id),
                amount TEXT NOT NULL, outcome TEXT CHECK (outcome IN ('settled', 'unknown'))
             );
             CREATE INDEX IF NOT EXISTS open_debits ON debits(id) WHERE outcome IS NULL;
             CREATE TABLE IF NOT EXISTS receipts (
                peer TEXT NOT NULL, op TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY(peer, op)
             );
             CREATE TABLE IF NOT EXISTS outbox (
                job TEXT NOT NULL UNIQUE, peer TEXT NOT NULL, op TEXT NOT NULL UNIQUE,
                body TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0,
                retry_after_ms INTEGER NOT NULL DEFAULT 0, rejection TEXT
             );
             CREATE TABLE IF NOT EXISTS extension_requests (
                seat TEXT NOT NULL, request_id TEXT NOT NULL, role TEXT NOT NULL,
                worker TEXT NOT NULL, coordinator TEXT NOT NULL, session TEXT NOT NULL,
                extra TEXT NOT NULL, reason TEXT NOT NULL, remaining_work TEXT NOT NULL,
                meter TEXT, status TEXT NOT NULL DEFAULT 'pending', outcome TEXT,
                credit_id TEXT, applied INTEGER NOT NULL DEFAULT 0,
                wake_delivered INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (seat, request_id)
             );",
        )?;
        Ok(())
    }

    pub(super) fn ensure_extensions(&self) -> Result<()> {
        let db = Connection::open(&self.0)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS extension_requests (
                seat TEXT NOT NULL, request_id TEXT NOT NULL, role TEXT NOT NULL,
                worker TEXT NOT NULL, coordinator TEXT NOT NULL, session TEXT NOT NULL,
                extra TEXT NOT NULL, reason TEXT NOT NULL, remaining_work TEXT NOT NULL,
                meter TEXT, status TEXT NOT NULL DEFAULT 'pending', outcome TEXT,
                credit_id TEXT, applied INTEGER NOT NULL DEFAULT 0,
                wake_delivered INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (seat, request_id)
             );",
        )?;
        let has_denied = {
            let mut query = db.prepare("PRAGMA table_info(bindings)")?;
            let mut names = query.query_map([], |row| row.get::<_, String>(1))?;
            names.any(|name| name.is_ok_and(|name| name == "denied"))
        };
        if !has_denied {
            db.execute_batch("ALTER TABLE bindings ADD COLUMN denied TEXT;")?;
        }
        Ok(())
    }

    pub(super) fn home(&self) -> &Path {
        self.0
            .parent()
            .and_then(Path::parent)
            .unwrap_or_else(|| Path::new("."))
    }

    pub(super) fn connect(&self) -> Result<Connection> {
        let db = Connection::open_with_flags(&self.0, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")?;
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

pub(super) fn tree(db: &Connection) -> Result<BudgetTree> {
    let state: Option<String> = db
        .query_row("SELECT state FROM tree WHERE id=0", [], |row| row.get(0))
        .optional()?;
    match state {
        Some(state) => Ok(serde_json::from_str(&state)?),
        None => Ok(BudgetTree::default()),
    }
}

pub(super) fn save_tree(db: &Connection, tree: &BudgetTree) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO tree(id,state) VALUES(0,?1)",
        [serde_json::to_string(tree)?],
    )?;
    Ok(())
}

pub(super) fn receipt(db: &Connection, peer: DaemonId, op: OpId) -> Result<Option<BudgetReceipt>> {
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

pub(super) fn save_receipt(db: &Connection, peer: DaemonId, receipt: &BudgetReceipt) -> Result<()> {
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
