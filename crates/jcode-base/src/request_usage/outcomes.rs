use super::{open, path};
use chrono::{DateTime, SecondsFormat, Utc};
use jcode_message_types::ToolDefinition;
use jcode_session_types::{SpawnLimitKind, WorkerIsolation};
use rusqlite::{Connection, params};
use std::{
    path::PathBuf,
    sync::{OnceLock, mpsc},
};

pub struct WorkerSpawn {
    pub session_id: String,
    pub coordinator_session_id: String,
    pub model: String,
    pub effort: Option<String>,
    pub profile: Option<String>,
    pub isolation: WorkerIsolation,
    pub daemon_socket: PathBuf,
}

#[derive(Clone, Copy)]
pub enum TerminalState {
    Completed,
    Failed,
    Stopped,
    TimedOut,
    BudgetExhausted,
}

impl TerminalState {
    pub fn from_swarm_status(status: &str, limit: Option<SpawnLimitKind>) -> Option<Self> {
        Some(match (status, limit) {
            ("stopped", _) => Self::Stopped,
            ("ready" | "completed" | "done" | "failed", Some(SpawnLimitKind::Runtime))
            | ("timed_out", _) => Self::TimedOut,
            ("ready" | "completed" | "done" | "failed", Some(_)) | ("budget_exhausted", _) => {
                Self::BudgetExhausted
            }
            ("ready" | "completed" | "done", None) => Self::Completed,
            ("failed" | "crashed", None) => Self::Failed,
            _ => return None,
        })
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::TimedOut => "timed_out",
            Self::BudgetExhausted => "budget_exhausted",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ReportVerdict {
    Pass,
    Issues,
    Blocked,
}

impl ReportVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Issues => "ISSUES",
            Self::Blocked => "BLOCKED",
        }
    }
}

pub fn report_verdict(report: &str) -> Option<ReportVerdict> {
    let report = report
        .trim_start()
        .trim_start_matches(['*', '#', '_'])
        .trim_start();
    [
        ReportVerdict::Pass,
        ReportVerdict::Issues,
        ReportVerdict::Blocked,
    ]
    .into_iter()
    .find(|token| {
        report.strip_prefix(token.as_str()).is_some_and(|rest| {
            rest.chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric() && c != '_')
        })
    })
}

pub enum RequestRole {
    Root,
    Worker,
}

pub struct RequestPrefix {
    pub system_bytes: usize,
    pub tools: Vec<ToolDefinition>,
}

pub struct RequestContext {
    pub request_id: String,
    pub session_id: String,
    pub role: RequestRole,
    pub profile: Option<String>,
    pub prefix: Option<RequestPrefix>,
}

enum Event {
    Spawn(WorkerSpawn, Option<tokio::sync::oneshot::Sender<()>>),
    Daemon(PathBuf, u32),
    Finish(String, TerminalState, Option<ReportVerdict>),
    ToolCall(String),
    ToolError(String),
    Request(RequestContext),
    Unsent(String),
}

struct Entry {
    path: PathBuf,
    at: DateTime<Utc>,
    event: Event,
}

static WRITER: OnceLock<Option<mpsc::Sender<Entry>>> = OnceLock::new();

fn enqueue(event: Event) {
    let result = path().and_then(|path| {
        let writer = WRITER.get_or_init(|| {
            let (tx, rx) = mpsc::channel();
            match std::thread::Builder::new()
                .name("request-context".into())
                .spawn(move || write_loop(rx))
            {
                Ok(_) => Some(tx),
                Err(error) => {
                    crate::logging::warn(&format!("Cannot create request context writer: {error}"));
                    None
                }
            }
        });
        if let Some(writer) = writer {
            writer
                .send(Entry {
                    path,
                    at: Utc::now(),
                    event,
                })
                .map_err(|_| anyhow::anyhow!("request context writer closed"))?;
        }
        Ok(())
    });
    if let Err(error) = result {
        crate::logging::warn(&format!("Cannot queue request context: {error:#}"));
    }
}

pub async fn register_worker(spawn: WorkerSpawn) {
    let (written, receipt) = tokio::sync::oneshot::channel();
    enqueue(Event::Spawn(spawn, Some(written)));
    let _ = receipt.await;
}

pub fn register_daemon(socket: PathBuf) {
    enqueue(Event::Daemon(socket, std::process::id()));
}

pub fn finish_worker(session_id: &str, state: TerminalState, verdict: Option<ReportVerdict>) {
    enqueue(Event::Finish(session_id.into(), state, verdict));
}

pub fn record_tool_call(session_id: &str) {
    enqueue(Event::ToolCall(session_id.into()));
}

pub fn record_tool_error(session_id: &str) {
    enqueue(Event::ToolError(session_id.into()));
}

pub fn record_request_context(request: RequestContext) {
    enqueue(Event::Request(request));
}

pub fn mark_request_unsent(request_id: &str) {
    enqueue(Event::Unsent(request_id.into()));
}

fn write_loop(rx: mpsc::Receiver<Entry>) {
    let mut connection = None;
    for entry in rx {
        let result = (|| {
            if !connection
                .as_ref()
                .is_some_and(|(path, _)| path == &entry.path)
            {
                connection = Some((entry.path.clone(), open_outcomes(&entry.path)?));
            }
            let (_, db) = connection.as_mut().expect("writer opened its connection");
            write_event(
                db,
                entry.event,
                &entry.at.to_rfc3339_opts(SecondsFormat::Nanos, true),
            )
        })();
        if let Err(error) = result {
            crate::logging::warn(&format!("Cannot write request context: {error:#}"));
        }
    }
}

fn open_outcomes(path: &std::path::Path) -> anyhow::Result<Connection> {
    let db = open(path)?;
    db.execute_batch(include_str!("outcomes.sql"))?;
    Ok(db)
}

fn write_event(db: &mut Connection, event: Event, at: &str) -> anyhow::Result<()> {
    match event {
        Event::Spawn(spawn, written) => {
            let isolation = spawn.isolation.to_string();
            db.execute(
                "INSERT INTO worker_runs (session_id, coordinator_session_id, model, effort, profile,
                     isolation, spawned_at, daemon_socket, daemon_pid) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
                 ON CONFLICT(session_id) DO NOTHING",
                params![spawn.session_id, spawn.coordinator_session_id, spawn.model, spawn.effort,
                    spawn.profile, isolation, at, spawn.daemon_socket.to_string_lossy(), std::process::id()],
            )?;
            if let Some(written) = written {
                let _ = written.send(());
            }
        }
        Event::Daemon(socket, pid) => {
            db.execute(
                "UPDATE worker_runs SET ended_at = ?1, terminal_state = 'failed'
                 WHERE ended_at IS NULL AND daemon_socket = ?2 AND daemon_pid != ?3",
                params![at, socket.to_string_lossy(), pid],
            )?;
        }
        Event::Finish(session, state, verdict) => {
            db.execute(
                "UPDATE worker_runs SET ended_at = ?1, terminal_state = ?2, verdict = ?3
                 WHERE session_id = ?4 AND ended_at IS NULL",
                params![
                    at,
                    state.as_str(),
                    verdict.map(ReportVerdict::as_str),
                    session
                ],
            )?;
        }
        Event::ToolCall(session) => {
            db.execute(
                "UPDATE worker_runs SET tool_calls = tool_calls + 1
                WHERE session_id = ?1 AND ended_at IS NULL",
                [session],
            )?;
        }
        Event::ToolError(session) => {
            db.execute(
                "UPDATE worker_runs SET tool_errors = tool_errors + 1
                WHERE session_id = ?1 AND ended_at IS NULL",
                [session],
            )?;
        }
        Event::Request(request) => write_request(db, request, at)?,
        Event::Unsent(id) => {
            let tx = db.transaction()?;
            tx.execute(
                "UPDATE request_context SET unsent = 1 WHERE request_id = ?1",
                [&id],
            )?;
            tx.execute(
                "DELETE FROM session_first_prefix WHERE request_id = ?1",
                [&id],
            )?;
            tx.commit()?;
        }
    }
    Ok(())
}

fn write_request(db: &mut Connection, request: RequestContext, at: &str) -> anyhow::Result<()> {
    let role = match request.role {
        RequestRole::Root => "root",
        RequestRole::Worker => "worker",
    };
    let tx = db.transaction()?;
    let inserted = tx.execute(
        "INSERT INTO request_context (request_id, session_id, at, role, profile)
        VALUES (?1,?2,?3,?4,?5) ON CONFLICT(request_id) DO NOTHING",
        params![
            request.request_id,
            request.session_id,
            at,
            role,
            request.profile
        ],
    )?;
    if inserted != 0
        && let Some(prefix) = request.prefix
    {
        let eager: Vec<_> = prefix
            .tools
            .iter()
            .filter(|tool| !tool.defer_loading)
            .collect();
        let tool_definition_bytes = serde_json::to_vec(&eager)?.len();
        tx.execute("INSERT INTO session_first_prefix
            SELECT ?1, ?2, ?3, ?4, ?5, ?6
            WHERE NOT EXISTS (SELECT 1 FROM request_context WHERE session_id = ?1 AND request_id != ?2 AND unsent = 0)
              AND NOT EXISTS (SELECT 1 FROM requests WHERE session_id = ?1 AND julianday(at) < julianday(?7))
              AND NOT EXISTS (SELECT 1 FROM unknown_attempts WHERE session_id = ?1 AND julianday(at) < julianday(?7))
            ON CONFLICT(session_id) DO NOTHING",
            params![request.session_id, request.request_id, prefix.system_bytes, tool_definition_bytes,
                eager.len(), prefix.tools.len() - eager.len(), at])?;
    }
    Ok(tx.commit()?)
}

#[cfg(test)]
mod tests;
