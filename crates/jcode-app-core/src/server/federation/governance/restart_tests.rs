use std::{ffi::OsString, path::Path, sync::Arc, time::Duration};

use super::*;
use crate::protocol::swarm_roster::RosterLifecycle;
use crate::server::Server;
use crate::server::harness_listener::federation::roster;
use jcode_federation_types::{
    Cursor, DaemonId,
    governance::{Receipt, SwarmId},
    roster::{SeatBinding, SeatLifecycle, StopProof},
};

struct EnvRestore {
    home: Option<OsString>,
    runtime: Option<OsString>,
    socket: Option<OsString>,
}

impl EnvRestore {
    fn set(home: &Path) -> Self {
        let restore = Self {
            home: jcode_env::var_os("JCODE_HOME"),
            runtime: jcode_env::var_os("JCODE_RUNTIME_DIR"),
            socket: jcode_env::var_os("JCODE_SOCKET"),
        };
        crate::env::set_var("JCODE_HOME", home);
        crate::env::set_var("JCODE_RUNTIME_DIR", home.join("runtime"));
        crate::env::set_var("JCODE_SOCKET", home.join("daemon.sock"));
        restore
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        match self.home.take() {
            Some(value) => crate::env::set_var("JCODE_HOME", value),
            None => crate::env::remove_var("JCODE_HOME"),
        }
        match self.runtime.take() {
            Some(value) => crate::env::set_var("JCODE_RUNTIME_DIR", value),
            None => crate::env::remove_var("JCODE_RUNTIME_DIR"),
        }
        match self.socket.take() {
            Some(value) => crate::env::set_var("JCODE_SOCKET", value),
            None => crate::env::remove_var("JCODE_SOCKET"),
        }
    }
}

fn no_hosted_stop(
    _: &crate::server::ServerHandles,
    _: String,
) -> futures::future::BoxFuture<'static, anyhow::Result<Vec<String>>> {
    Box::pin(async { Ok(Vec::new()) })
}

struct RestartState {
    server: Server,
    roster: Arc<roster::Roster>,
    session: String,
    binding: SeatBinding,
    root: DaemonId,
}

async fn stopped_restart_state(home: &Path) -> RestartState {
    let session = "session_finch";
    let swarm = SwarmId(OP);
    let seat = super::super::projection::seat_id(swarm, session);
    let root = DaemonId::from_bytes([1; 32]);
    let selector = SeatSelector { swarm, seat };
    // A saved governance stop receipt survives the restart, but the detached
    // roster proof task did not; the roster record still has Running.
    let gov = setup(home, Arc::new(SessionManager::new()));
    let payload =
        jcode_federation_types::governance::payload_digest(&(selector, Command::Stop {})).unwrap();
    gov.store
        .save_claim(
            &"controller".parse().unwrap(),
            OP,
            &super::super::store::Claim {
                payload,
                receipt: Some(Receipt {
                    op: OP,
                    seat: selector,
                    effect: jcode_federation_types::governance::Effect::StopAccepted {
                        stopped: None,
                        detail: None,
                    },
                }),
            },
        )
        .unwrap();
    drop(gov);
    let dir = home.join("federation");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("roster-seats"),
        format!(
            "execute {} session_root {session} {root} root@coordinator\n",
            seat.0
        ),
    )
    .unwrap();
    let before = roster::Roster::new(dir.clone());
    before.refresh_bindings().unwrap();
    roster::note_hosted_phase_test(&before, seat, SeatLifecycle::Running).unwrap();
    drop(before);

    let server = Server::new(Arc::new(EndTurn));
    let (mut member, mut events) = running_member(session, "native");
    member.status = "stopped".into();
    server
        .handles
        .swarm_state
        .members
        .write()
        .await
        .insert(session.into(), member);
    tokio::spawn(async move { while events.recv().await.is_some() {} });
    let roster = roster::Roster::new(dir);
    roster::start(
        &roster,
        &server.handles,
        no_hosted_stop,
        super::super::super::request::Outbox::channel().0,
    );
    let binding = SeatBinding {
        seat,
        coordinator: "session_root".parse().unwrap(),
        executor: session.parse().unwrap(),
    };
    RestartState {
        server,
        roster,
        session: session.into(),
        binding,
        root,
    }
}

async fn wait_for_proof(state: &RestartState) -> StopProof {
    let mut stopped = None;
    for _ in 0..20 {
        if let Ok(Some(event)) = state.roster.hosted_event(state.root, &state.binding)
            && let SeatLifecycle::Stopped { proof } = event.lifecycle
        {
            stopped = Some(proof);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stopped.expect("startup sampling must recover the executor proof")
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn after_restart_a_stopped_executor_seat_recovers_roster_proof_on_startup() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _env = EnvRestore::set(home.path());
    let state = stopped_restart_state(home.path()).await;
    let StopProof { op } = wait_for_proof(&state).await;
    let row = roster::rows_for(&state.session).remove(0);
    assert_eq!(row.stop, None);
    assert_eq!(
        row.execution.unwrap().lifecycle,
        RosterLifecycle::Stopped {
            proof_op: op.to_string()
        }
    );
    drop(state.server);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn startup_roster_proof_recovery_is_idempotent() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _env = EnvRestore::set(home.path());
    let state = stopped_restart_state(home.path()).await;
    wait_for_proof(&state).await;
    let first = state
        .roster
        .hosted_event(state.root, &state.binding)
        .unwrap()
        .unwrap();
    let count_stopped = || {
        state
            .roster
            .hosted_events(state.root, &state.binding, Cursor(0))
            .unwrap()
            .0
            .iter()
            .filter(|event| matches!(event.lifecycle, SeatLifecycle::Stopped { .. }))
            .count()
    };
    assert_eq!(count_stopped(), 1);
    roster::publish_local_stop(vec![state.session.clone()]).await;
    assert_eq!(
        state
            .roster
            .hosted_event(state.root, &state.binding)
            .unwrap()
            .unwrap(),
        first
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        state
            .roster
            .hosted_event(state.root, &state.binding)
            .unwrap()
            .unwrap(),
        first
    );
    assert_eq!(count_stopped(), 1);
    drop(state.server);
}
