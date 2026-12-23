//! A turn waiting at a routing gate holds the session's agent. Another window
//! on the session must still queue, delete and stop, and a prompt queued at
//! the gate runs once after it.

use super::*;
use serde_json::json;

const ACCOUNT: &str = "terminal-socket-test";

/// Every turn of the fixture provider stops at a gate: its local spend is past
/// a budget that asks the human.
fn gate_every_turn() {
    let home = crate::storage::jcode_dir().unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[routing]\nmode = \"auto\"\n\
             [[routing.accounts]]\nid = \"{ACCOUNT}\"\npriority = 1\n\
             [[routing.budgets]]\nname = \"gate-test\"\naccount = \"{ACCOUNT}\"\n\
             meter = \"ledger\"\nwindow = \"5h\"\nunit = \"usd\"\nlimit = 1.0\naction = \"ask\"\n"
        ),
    )
    .unwrap();
    crate::config::Config::invalidate_cache();
    jcode_base::routing_meters::record_priced_spend(ACCOUNT, "fixture", 5.0, 10);
}

async fn send(writer: &mut crate::transport::WriteHalf, value: serde_json::Value) {
    writer
        .write_all(format!("{value}\n").as_bytes())
        .await
        .unwrap();
}

async fn until(
    reader: &mut BufReader<crate::transport::ReadHalf>,
    what: &str,
    predicate: impl Fn(&ServerEvent) -> bool,
) -> ServerEvent {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            let event: ServerEvent = serde_json::from_str(&line).unwrap();
            let event = match event {
                ServerEvent::TurnEvent { event, .. } => *event,
                event => event,
            };
            if predicate(&event) {
                return event;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {what}"))
}

type Connection = (
    BufReader<crate::transport::ReadHalf>,
    crate::transport::WriteHalf,
);

async fn connect(socket: &std::path::Path) -> Connection {
    let (reader, writer) = crate::transport::Stream::connect(socket)
        .await
        .unwrap()
        .into_split();
    (BufReader::new(reader), writer)
}

struct Gate {
    session_id: String,
    gate_id: String,
    owner: Connection,
    peer: Connection,
}

/// Start a turn that waits at a gate, then attach a second window to it.
async fn open_gate(
    server: &crate::server::Server,
    socket: &std::path::Path,
    home: &IsolatedReloadRecoveryEnv,
) -> Gate {
    let (mut reader, mut writer) = connect(socket).await;
    send(
        &mut writer,
        json!({"type":"subscribe","id":1,"working_dir":home._home.path()}),
    )
    .await;
    until(&mut reader, "subscribe", |e| {
        matches!(e, ServerEvent::Done { id: 1 })
    })
    .await;
    let session_id = server
        .handles
        .sessions
        .snapshot()
        .await
        .keys()
        .next()
        .unwrap()
        .clone();
    gate_every_turn();
    send(
        &mut writer,
        json!({"type":"message","id":2,"content":"first turn"}),
    )
    .await;
    let ServerEvent::RoutingGate { gate_id, .. } = until(&mut reader, "routing gate", |e| {
        matches!(e, ServerEvent::RoutingGate { .. })
    })
    .await
    else {
        unreachable!()
    };
    let (mut peer_reader, mut peer_writer) = connect(socket).await;
    send(
        &mut peer_writer,
        json!({"type":"subscribe","id":20,"target_session_id":session_id}),
    )
    .await;
    until(&mut peer_reader, "peer subscribe", |e| {
        matches!(e, ServerEvent::Done { id: 20 })
    })
    .await;
    Gate {
        session_id,
        gate_id,
        owner: (reader, writer),
        peer: (peer_reader, peer_writer),
    }
}

fn user_texts_containing(provider: &TerminalSocketProvider, needle: &str) -> usize {
    provider.messages.lock().unwrap().last().map_or(0, |texts| {
        texts.iter().filter(|text| text.contains(needle)).count()
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_queued_at_a_routing_gate_is_listed_deletable_and_runs_once_after_it() {
    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let provider = TerminalSocketProvider::default();
    let socket = home._runtime.path().join("gate-queue.sock");
    let server = crate::server::Server::new_with_paths(
        Arc::new(provider.clone()),
        socket.clone(),
        home._runtime.path().join("gate-queue-debug.sock"),
    );
    let runtime = server.runtime();
    let handle = runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&socket).unwrap());
    let Gate {
        session_id,
        gate_id,
        owner,
        peer: (mut reader, mut writer),
    } = open_gate(&server, &socket, &home).await;

    for (id, client_id, content) in [
        (21, "kept", "queued at the gate"),
        (22, "dropped", "deleted at the gate"),
    ] {
        send(&mut writer, json!({"type":"queue_prompt","id":id,"client_id":client_id,"content":content,"mode":"queue"})).await;
        until(
            &mut reader,
            "queue_prompt ack",
            |e| matches!(e, ServerEvent::Ack { id: n } if *n == id),
        )
        .await;
    }
    send(
        &mut writer,
        json!({"type":"remove_queued_prompt","id":23,"client_id":"test","prompt_id":"dropped"}),
    )
    .await;
    until(&mut reader, "removal", |e| {
        matches!(e, ServerEvent::QueuedPromptRemoved { id: 23, .. })
    })
    .await;
    send(&mut writer, json!({"type":"get_queued_prompts","id":24})).await;
    let ServerEvent::QueuedPrompts { prompts, .. } = until(&mut reader, "queue listing", |e| {
        matches!(e, ServerEvent::QueuedPrompts { id: 24, .. })
    })
    .await
    else {
        unreachable!()
    };
    assert_eq!(
        prompts
            .iter()
            .map(|prompt| prompt.client_id.as_str())
            .collect::<Vec<_>>(),
        ["kept"]
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);

    assert!(jcode_base::routing_service::global().answer_gate(
        &session_id,
        &gate_id,
        crate::protocol::RoutingGateChoice::Ack { minutes: 30 },
    ));
    tokio::time::timeout(Duration::from_secs(10), provider.first_started.notified())
        .await
        .expect("the gated turn did not run after the answer");
    provider.finish_first.notify_one();
    tokio::time::timeout(Duration::from_secs(10), async {
        while provider.calls.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the prompt queued at the gate did not run");
    tokio::time::timeout(
        Duration::from_secs(10),
        crate::turn_activity::global().wait_until_idle(&session_id),
    )
    .await
    .expect("the queued turn did not finish");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    assert_eq!(user_texts_containing(&provider, "queued at the gate"), 1);
    assert_eq!(user_texts_containing(&provider, "deleted at the gate"), 0);

    drop(owner);
    drop((reader, writer));
    runtime.shutdown().await;
    handle.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_from_another_window_ends_a_turn_waiting_at_a_routing_gate() {
    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let provider = TerminalSocketProvider::default();
    let socket = home._runtime.path().join("gate-stop.sock");
    let server = crate::server::Server::new_with_paths(
        Arc::new(provider.clone()),
        socket.clone(),
        home._runtime.path().join("gate-stop-debug.sock"),
    );
    let runtime = server.runtime();
    let handle = runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&socket).unwrap());
    let Gate {
        session_id,
        gate_id,
        owner: (mut owner_reader, owner_writer),
        peer: (mut reader, mut writer),
    } = open_gate(&server, &socket, &home).await;
    assert!(crate::turn_cancel_registry::has_active_turn(&session_id));

    send(&mut writer, json!({"type":"cancel","id":30})).await;
    until(&mut reader, "cancel ack", |e| {
        matches!(e, ServerEvent::Ack { id: 30 })
    })
    .await;
    until(
        &mut owner_reader,
        "gate close",
        |e| matches!(e, ServerEvent::RoutingGateClosed { gate_id: closed } if *closed == gate_id),
    )
    .await;
    tokio::time::timeout(
        Duration::from_secs(5),
        crate::turn_activity::global().wait_until_idle(&session_id),
    )
    .await
    .expect("the stopped turn did not leave the gate");
    assert!(!crate::turn_cancel_registry::has_active_turn(&session_id));
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);

    drop((owner_reader, owner_writer));
    drop((reader, writer));
    runtime.shutdown().await;
    handle.await.unwrap();
}
