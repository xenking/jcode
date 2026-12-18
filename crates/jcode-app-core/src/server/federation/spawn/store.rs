//! Durable records for remote spawn on both daemons.
//!
//! One SQLite file per daemon holds receipts keyed by `(peer, op)` and one
//! row per seat generation. R stores coordinator seats, W stores hosted
//! attempts. A state change and its receipt commit in the same transaction.

use std::{path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use jcode_federation_types::{
    DaemonId, OpId, SeatId, SessionKey,
    budget::CreditId,
    spawn::{AttemptId, SpawnReceipt},
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

#[derive(Clone)]
pub(super) struct Store(std::path::PathBuf);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RemoteState {
    Preparing,
    Prepared,
    Committed,
    StopPending,
    StopUnconfirmed,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct HostProof {
    pub host: String,
    pub sessions: Vec<SessionKey>,
    pub best_effort: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct CoordinatorSeat {
    pub attempt: AttemptId,
    pub coordinator: SessionKey,
    pub peer: DaemonId,
    pub host_label: String,
    pub address: String,
    pub workspace: String,
    pub model: String,
    pub executor: Option<SessionKey>,
    pub state: RemoteState,
    pub prepare_op: OpId,
    pub commit_op: OpId,
    pub stop_op: Option<OpId>,
    pub reported_status: Option<String>,
    pub report: Option<String>,
    pub credit: Option<CreditId>,
    pub credit_sent: bool,
    pub proof: Vec<HostProof>,
    pub isolation: Option<String>,
    pub lease_length_ms: u64,
    pub last_lease_ms: Option<u64>,
    pub stop_requested_ms: Option<u64>,
    pub prepare: jcode_federation_types::spawn::PrepareRequest,
    pub prompt: String,
    pub label: Option<String>,
    #[serde(default)]
    pub wake_sent: bool,
    #[serde(default)]
    pub woke_report_id: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HostState {
    Staged,
    Committed,
    Stopping,
    Stopped,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HostSeat {
    pub attempt: AttemptId,
    pub coordinator: SessionKey,
    pub coordinator_daemon: DaemonId,
    pub coordinator_address: String,
    pub address: String,
    pub workspace: String,
    pub model: String,
    pub label: Option<String>,
    pub state: HostState,
    pub session: Option<SessionKey>,
    pub lease_length_ms: u64,
    pub commit_op: Option<OpId>,
    pub stop_op: Option<OpId>,
    pub stop_sessions: Vec<SessionKey>,
    pub effort: Option<String>,
    #[serde(default)]
    pub initial_prompt: Option<String>,
    #[serde(default)]
    pub route_provider: String,
    #[serde(default)]
    pub api_method: String,
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    #[serde(default)]
    pub runtime_secs: Option<u64>,
    #[serde(default)]
    pub runtime_stopped: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)]
pub(super) enum SeatBody {
    Coordinator(CoordinatorSeat),
    Host(HostSeat),
}

impl Store {
    pub(super) fn new(home: &Path) -> Self {
        Self(home.join("federation").join("spawn.sqlite3"))
    }

    pub(super) fn initialize(&self) -> Result<()> {
        if let Some(parent) = self.0.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let db = Connection::open(&self.0)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS receipts (
                peer TEXT NOT NULL, op TEXT NOT NULL, body TEXT NOT NULL,
                PRIMARY KEY(peer, op)
             );
             CREATE TABLE IF NOT EXISTS seats (
                seat TEXT NOT NULL, generation INTEGER NOT NULL,
                role TEXT NOT NULL, body TEXT NOT NULL,
                PRIMARY KEY(seat, generation)
             );
             CREATE TABLE IF NOT EXISTS current (
                seat TEXT PRIMARY KEY, generation INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS reports (
                seat TEXT NOT NULL, generation INTEGER NOT NULL,
                status TEXT NOT NULL, report TEXT,
                next_id INTEGER NOT NULL, acked INTEGER NOT NULL,
                PRIMARY KEY(seat, generation)
             );",
        )?;
        migrate_legacy_prepare(&db)?;
        Ok(())
    }

    pub(super) fn connect(&self) -> Result<Connection> {
        let db = Connection::open_with_flags(
            &self.0,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_CREATE,
        )?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch("PRAGMA synchronous=FULL;")?;
        Ok(db)
    }

    pub(super) fn commit<T>(
        &self,
        change: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = change(&tx)?;
        tx.commit()?;
        Ok(result)
    }

    pub(super) fn receipt(&self, peer: DaemonId, op: OpId) -> Result<Option<SpawnReceipt>> {
        let db = self.connect()?;
        receipt(&db, peer, op)
    }

    pub(super) fn save_receipt(
        &self,
        tx: &Transaction<'_>,
        peer: DaemonId,
        receipt: &SpawnReceipt,
    ) -> Result<()> {
        tx.execute(
            "INSERT INTO receipts(peer,op,body) VALUES(?1,?2,?3)",
            params![
                peer.to_string(),
                receipt.op.to_string(),
                serde_json::to_string(receipt)?
            ],
        )?;
        Ok(())
    }

    pub(super) fn save_seat(
        &self,
        tx: &Transaction<'_>,
        seat: SeatId,
        generation: u64,
        body: &SeatBody,
    ) -> Result<()> {
        self.save_seat_only(tx, seat, generation, body)?;
        tx.execute(
            "INSERT INTO current(seat,generation) VALUES(?1,?2)
             ON CONFLICT(seat) DO UPDATE SET generation=excluded.generation",
            params![seat.0.to_string(), generation as i64],
        )?;
        Ok(())
    }

    /// Save a seat generation without making it current (older attempts).
    pub(super) fn save_seat_only(
        &self,
        tx: &Transaction<'_>,
        seat: SeatId,
        generation: u64,
        body: &SeatBody,
    ) -> Result<()> {
        let role = match body {
            SeatBody::Coordinator(_) => "coordinator",
            SeatBody::Host(_) => "host",
        };
        tx.execute(
            "INSERT INTO seats(seat,generation,role,body) VALUES(?1,?2,?3,?4)
             ON CONFLICT(seat,generation) DO UPDATE SET role=excluded.role,body=excluded.body",
            params![
                seat.0.to_string(),
                generation as i64,
                role,
                serde_json::to_string(body)?
            ],
        )?;
        Ok(())
    }

    pub(super) fn load_seat(&self, seat: SeatId, generation: u64) -> Result<Option<SeatBody>> {
        let db = self.connect()?;
        load_seat(&db, seat, generation)
    }

    pub(super) fn current_seat(&self, seat: SeatId) -> Result<Option<SeatBody>> {
        let db = self.connect()?;
        let generation: Option<i64> = db
            .query_row(
                "SELECT generation FROM current WHERE seat=?1",
                [seat.0.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let Some(generation) = generation else {
            return Ok(None);
        };
        load_seat(&db, seat, generation as u64)
    }

    /// Logged best-effort read for paths that have no error channel.
    pub(super) fn current_seat_logged(&self, seat: SeatId) -> Option<SeatBody> {
        match self.current_seat(seat) {
            Ok(body) => body,
            Err(error) => {
                crate::logging::warn(&format!("federation spawn seat read: {error:#}"));
                None
            }
        }
    }

    pub(super) fn load_seat_logged(&self, seat: SeatId, generation: u64) -> Option<SeatBody> {
        match self.load_seat(seat, generation) {
            Ok(body) => body,
            Err(error) => {
                crate::logging::warn(&format!("federation spawn seat read: {error:#}"));
                None
            }
        }
    }

    /// Persist a lease timestamp only while the attempt is still committed.
    pub(super) fn update_lease(
        &self,
        attempt: AttemptId,
        peer: DaemonId,
        now_ms: u64,
    ) -> Result<Option<CoordinatorSeat>> {
        self.commit(|tx| {
            let Some(mut seat) = load_coordinator(tx, attempt)? else {
                return Ok(None);
            };
            if seat.attempt != attempt || seat.peer != peer || seat.state != RemoteState::Committed
            {
                return Ok(None);
            }
            if crate::turn_activity::session_is_stopped(seat.coordinator.as_str()) {
                return Ok(None);
            }
            seat.last_lease_ms = Some(now_ms);
            self.save_seat(
                tx,
                seat.attempt.seat,
                seat.attempt.generation,
                &SeatBody::Coordinator(seat.clone()),
            )?;
            Ok(Some(seat))
        })
    }

    pub(super) fn update_report(
        &self,
        attempt: AttemptId,
        peer: DaemonId,
        status: &str,
        report: Option<&str>,
    ) -> Result<bool> {
        self.commit(|tx| {
            let Some(mut seat) = load_coordinator(tx, attempt)? else {
                return Ok(false);
            };
            if seat.peer != peer {
                return Ok(false);
            }
            seat.reported_status = Some(status.to_owned());
            if status == "stopped" && seat.state == RemoteState::Committed {
                seat.state = RemoteState::Stopped;
            }
            if !matches!(
                status,
                "ready" | "completed" | "failed" | "crashed" | "stopped"
            ) {
                seat.wake_sent = false;
            }
            if let Some(text) = report {
                seat.report = Some(text.to_owned());
            }
            self.save_seat(
                tx,
                seat.attempt.seat,
                seat.attempt.generation,
                &SeatBody::Coordinator(seat),
            )?;
            Ok(true)
        })
    }

    /// Mark the owner woken for a terminal report without replacing any other
    /// lifecycle field that may have advanced since the report loaded.
    pub(super) fn claim_wake(
        &self,
        attempt: AttemptId,
        peer: DaemonId,
        status: &str,
        report_id: Option<u64>,
    ) -> Result<Option<CoordinatorSeat>> {
        if !matches!(
            status,
            "ready" | "completed" | "failed" | "crashed" | "stopped"
        ) {
            return Ok(None);
        }
        self.commit(|tx| {
            let Some(mut seat) = load_coordinator(tx, attempt)? else {
                return Ok(None);
            };
            if seat.peer != peer {
                return Ok(None);
            }
            if let Some(report_id) = report_id {
                if seat.woke_report_id == Some(report_id) {
                    return Ok(None);
                }
                seat.woke_report_id = Some(report_id);
            } else if seat.wake_sent {
                return Ok(None);
            }
            seat.wake_sent = true;
            self.save_seat(
                tx,
                seat.attempt.seat,
                seat.attempt.generation,
                &SeatBody::Coordinator(seat.clone()),
            )?;
            Ok(Some(seat))
        })
    }

    /// Reserve the report identity for a hosted seat's current completion
    /// state. The identity is minted once when the state changes and kept
    /// until the coordinator acknowledges it, including across a restart.
    pub(super) fn reserve_report(
        &self,
        attempt: AttemptId,
        status: &str,
        report: Option<&str>,
    ) -> Result<Option<u64>> {
        self.commit(|tx| {
            let existing: Option<(String, Option<String>, i64, i64)> = tx
                .query_row(
                    "SELECT status, report, next_id, acked FROM reports
                     WHERE seat=?1 AND generation=?2",
                    params![attempt.seat.0.to_string(), attempt.generation as i64],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            if let Some((stored_status, stored_report, id, acked)) = existing {
                if stored_status == status && stored_report.as_deref() == report {
                    return Ok((acked == 0).then_some(id as u64));
                }
                let next = id.saturating_add(1);
                tx.execute(
                    "UPDATE reports SET status=?1, report=?2, next_id=?3, acked=0
                     WHERE seat=?4 AND generation=?5",
                    params![
                        status,
                        report,
                        next,
                        attempt.seat.0.to_string(),
                        attempt.generation as i64
                    ],
                )?;
                return Ok(Some(next as u64));
            }
            tx.execute(
                "INSERT INTO reports(seat,generation,status,report,next_id,acked)
                 VALUES(?1,?2,?3,?4,1,0)",
                params![
                    attempt.seat.0.to_string(),
                    attempt.generation as i64,
                    status,
                    report
                ],
            )?;
            Ok(Some(1))
        })
    }

    /// Mark the completion's report identity acknowledged so a restart does
    /// not send that completion again.
    pub(super) fn ack_report(&self, attempt: AttemptId, id: u64) -> Result<()> {
        self.commit(|tx| {
            tx.execute(
                "UPDATE reports SET acked=1
                 WHERE seat=?1 AND generation=?2 AND next_id=?3",
                params![
                    attempt.seat.0.to_string(),
                    attempt.generation as i64,
                    id as i64
                ],
            )?;
            Ok(())
        })
    }

    /// Whether a terminal completion report for this attempt was acknowledged
    /// by R. A non-terminal report such as `running` does not settle the
    /// attempt: the runtime-stopped seat still has its terminal report to send.
    pub(super) fn terminal_report_acked(&self, attempt: AttemptId) -> Result<bool> {
        let db = self.connect()?;
        let acked: Option<i64> = db
            .query_row(
                "SELECT acked FROM reports
                 WHERE seat=?1 AND generation=?2
                   AND status IN ('ready', 'completed', 'failed', 'crashed', 'stopped')",
                params![attempt.seat.0.to_string(), attempt.generation as i64],
                |row| row.get(0),
            )
            .optional()?;
        Ok(acked.is_some_and(|acked| acked != 0))
    }

    pub(super) fn all_seats(&self) -> Result<Vec<SeatBody>> {
        let db = self.connect()?;
        let mut query = db.prepare("SELECT body FROM seats ORDER BY seat, generation")?;
        let rows = query
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|body| Ok(serde_json::from_str(&body)?))
            .collect()
    }
}

pub(super) fn receipt(db: &Connection, peer: DaemonId, op: OpId) -> Result<Option<SpawnReceipt>> {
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

pub(super) fn load_seat(
    db: &Connection,
    seat: SeatId,
    generation: u64,
) -> Result<Option<SeatBody>> {
    let body: Option<String> = db
        .query_row(
            "SELECT body FROM seats WHERE seat=?1 AND generation=?2",
            params![seat.0.to_string(), generation as i64],
            |row| row.get(0),
        )
        .optional()?;
    body.map(|body| Ok(serde_json::from_str(&body)?))
        .transpose()
}

pub(super) fn load_coordinator(
    db: &Connection,
    attempt: AttemptId,
) -> Result<Option<CoordinatorSeat>> {
    Ok(match load_seat(db, attempt.seat, attempt.generation)? {
        Some(SeatBody::Coordinator(seat)) => Some(seat),
        _ => None,
    })
}

#[allow(dead_code)]
pub(super) fn load_host(db: &Connection, attempt: AttemptId) -> Result<Option<HostSeat>> {
    Ok(match load_seat(db, attempt.seat, attempt.generation)? {
        Some(SeatBody::Host(seat)) => Some(seat),
        _ => None,
    })
}

#[allow(dead_code)]
pub(super) fn ensure_coordinator(seat: &SeatBody) -> Result<&CoordinatorSeat> {
    match seat {
        SeatBody::Coordinator(seat) => Ok(seat),
        SeatBody::Host(_) => anyhow::bail!("expected a coordinator seat record"),
    }
}

#[allow(dead_code)]
pub(super) fn ensure_host(seat: &SeatBody) -> Result<&HostSeat> {
    match seat {
        SeatBody::Host(seat) => Ok(seat),
        SeatBody::Coordinator(_) => anyhow::bail!("expected a host seat record"),
    }
}

#[allow(dead_code)]
pub(super) fn check_repeat(
    db: &Connection,
    peer: DaemonId,
    op: OpId,
    payload: jcode_federation_types::Digest,
) -> Result<Option<SpawnReceipt>, jcode_federation_types::spawn::SpawnRefusal> {
    let existing = receipt(db, peer, op).map_err(|error| {
        crate::logging::warn(&format!("federation spawn receipt read: {error:#}"));
        crate::server::harness_listener::federation::wire::spawn::SpawnRefusal::new(
            jcode_federation_types::spawn::SpawnRefusalKind::Unavailable,
            "could not read the spawn receipt",
        )
    })?;
    match existing {
        Some(existing) if existing.payload == payload => Ok(Some(existing)),
        Some(_) => Err(jcode_federation_types::spawn::SpawnRefusal::new(
            jcode_federation_types::spawn::SpawnRefusalKind::OpConflict,
            "this operation ID was used with a different payload",
        )),
        None => Ok(None),
    }
}

pub(super) fn fresh_op() -> OpId {
    OpId::from_bytes(uuid::Uuid::new_v4().into_bytes())
}

/// Older builds stored prepare requests without a resolved placement. Give
/// those durable records a legacy placeholder so historical seats still load,
/// while any re-driven prepare is refused by W's confirmation as stale.
fn migrate_legacy_prepare(db: &Connection) -> Result<()> {
    let rows: Vec<(String, i64, String)> = {
        let mut statement =
            db.prepare("SELECT seat, generation, body FROM seats WHERE role = 'coordinator'")?;
        let mapped = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        mapped.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (seat, generation, body) in rows {
        let mut value: serde_json::Value = match serde_json::from_str(&body) {
            Ok(value) => value,
            Err(error) => {
                crate::logging::warn(&format!(
                    "federation spawn legacy seat {seat} body: {error}"
                ));
                continue;
            }
        };
        let Some(prepare) = value
            .get_mut("Coordinator")
            .and_then(|body| body.get_mut("prepare"))
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        if prepare.contains_key("placement") {
            continue;
        }
        prepare.insert(
            "placement".to_owned(),
            serde_json::json!({
                "offer_revision": "0000000000000000000000000000000000000000000000000000000000000000",
                "manifest_digest": "0000000000000000000000000000000000000000000000000000000000000000",
                "route_id": "00000000000000000000000000000000",
                "route": "legacy:unknown",
                "api_method": "legacy",
                "tools": [],
                "dropped_optional_tools": []
            }),
        );
        let body = serde_json::to_string(&value)?;
        db.execute(
            "UPDATE seats SET body = ?3 WHERE seat = ?1 AND generation = ?2",
            params![seat, generation, body],
        )?;
    }
    Ok(())
}

#[allow(dead_code)]
pub(super) fn ensure_session_key(text: &str) -> Result<SessionKey> {
    let key: SessionKey = text.parse().context("invalid session key")?;
    ensure!(!key.as_str().is_empty(), "empty session key");
    Ok(key)
}
