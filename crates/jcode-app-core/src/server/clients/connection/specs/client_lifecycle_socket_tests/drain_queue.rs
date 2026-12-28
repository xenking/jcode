use super::desktop_capabilities::{send, until};
use super::*;
use serde_json::json;

struct Daemon {
    server: crate::server::Server,
    runtime: crate::server::runtime::ServerRuntime,
    accept_loop: tokio::task::JoinHandle<()>,
    reader: BufReader<crate::transport::ReadHalf>,
    writer: crate::transport::WriteHalf,
}

impl Daemon {
    async fn start(
        home: &IsolatedReloadRecoveryEnv,
        name: &str,
        provider: &TerminalSocketProvider,
        target_session_id: Option<&str>,
        client_name: Option<&str>,
    ) -> Self {
        let socket = home._runtime.path().join(format!("{name}.sock"));
        let server = crate::server::Server::new_with_paths(
            Arc::new(provider.clone()),
            socket.clone(),
            home._runtime.path().join(format!("{name}-debug.sock")),
        );
        let runtime = server.runtime();
        let accept_loop =
            runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&socket).unwrap());
        let (reader, mut writer) = crate::transport::Stream::connect(&socket)
            .await
            .unwrap()
            .into_split();
        let mut reader = BufReader::new(reader);
        let mut subscribe = json!({"type":"subscribe","id":1});
        match target_session_id {
            Some(id) => subscribe["target_session_id"] = json!(id),
            None => subscribe["working_dir"] = json!(home._home.path()),
        }
        if let Some(name) = client_name {
            subscribe["client_name"] = json!(name);
        }
        send(&mut writer, subscribe).await;
        until(&mut reader, |e| matches!(e, ServerEvent::Done { id: 1 })).await;
        Self {
            server,
            runtime,
            accept_loop,
            reader,
            writer,
        }
    }

    async fn session_id(&self) -> String {
        let sessions = self.server.handles.sessions.snapshot().await;
        sessions.keys().next().unwrap().clone()
    }

    async fn queue_prompt(&mut self, id: u64, client_id: &str, mode: &str) {
        send(
            &mut self.writer,
            json!({"type":"queue_prompt","id":id,"client_id":client_id,"content":format!("{client_id} prompt"),"mode":mode}),
        )
        .await;
        until(
            &mut self.reader,
            |e| matches!(e, ServerEvent::Ack { id: got } if *got == id),
        )
        .await;
    }

    async fn stop(self) {
        drop(self.writer);
        drop(self.reader);
        self.runtime.shutdown().await;
        self.accept_loop.await.unwrap();
    }
}

fn isolated_home() -> IsolatedReloadRecoveryEnv {
    let home = IsolatedReloadRecoveryEnv::new();
    std::fs::write(
        home._home.path().join("config.toml"),
        "[skill_suggestions]\nenabled = false\n",
    )
    .unwrap();
    crate::config::Config::invalidate_cache();
    home
}

/// Only an API client's session has a file before its first turn.
const API_CLIENT: Option<&str> = Some("jcode-desktop-test/1");

async fn queue_two_prompts_while_draining(
    home: &IsolatedReloadRecoveryEnv,
    mode: &str,
    client_name: Option<&str>,
) -> String {
    let provider = TerminalSocketProvider::default();
    let mut daemon = Daemon::start(home, "old", &provider, None, client_name).await;
    let session_id = daemon.session_id().await;
    let drain = crate::turn_activity::global().close_admission().unwrap();
    daemon.queue_prompt(2, "first", mode).await;
    daemon.queue_prompt(3, "second", mode).await;
    daemon.stop().await;
    drop(drain);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    session_id
}

#[tokio::test]
async fn prompts_queued_for_an_idle_session_during_a_drain_run_once_after_the_restart() {
    let _lock = crate::storage::lock_test_env();
    for (mode, client_name) in [
        ("after_yield", API_CLIENT),
        ("queue", API_CLIENT),
        ("steer", API_CLIENT),
        ("after_yield", None),
    ] {
        let home = isolated_home();
        let session_id = queue_two_prompts_while_draining(&home, mode, client_name).await;
        let provider = TerminalSocketProvider::default();
        let mut daemon =
            Daemon::start(&home, "new", &provider, Some(&session_id), client_name).await;
        tokio::time::timeout(Duration::from_secs(5), provider.first_started.notified())
            .await
            .unwrap_or_else(|_| panic!("{mode}: restored prompts must start a turn by themselves"));
        provider.finish_first.notify_one();
        until(&mut daemon.reader, |e| {
            matches!(e, ServerEvent::Done { id: 0 })
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let turns = provider.messages.lock().unwrap().clone();
        assert_eq!(turns.len(), 1, "{mode}: {turns:?}");
        let text = turns[0].join("\n");
        assert_eq!(text.matches("first prompt").count(), 1, "{mode}: {text}");
        assert_eq!(text.matches("second prompt").count(), 1, "{mode}: {text}");
        assert!(
            text.find("first prompt") < text.find("second prompt"),
            "{mode}: {text}"
        );
        assert!(
            crate::soft_interrupt_store::load(&session_id)
                .unwrap()
                .is_empty()
        );
        daemon.stop().await;
    }
}

#[tokio::test]
async fn prompts_queued_during_a_drain_do_not_start_a_stopped_session_after_the_restart() {
    let _lock = crate::storage::lock_test_env();
    let home = isolated_home();
    let session_id = queue_two_prompts_while_draining(&home, "after_yield", API_CLIENT).await;
    drop(crate::turn_activity::global().stop(&session_id).unwrap());
    let provider = TerminalSocketProvider::default();
    let daemon = Daemon::start(&home, "new", &provider, Some(&session_id), API_CLIENT).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    let saved = crate::soft_interrupt_store::load(&session_id).unwrap();
    assert_eq!(saved.len(), 2);
    daemon.stop().await;
}

#[tokio::test]
async fn a_prompt_queued_behind_a_running_turn_during_a_drain_keeps_waiting_for_it() {
    let _lock = crate::storage::lock_test_env();
    let home = isolated_home();
    let provider = TerminalSocketProvider::default();
    let mut daemon = Daemon::start(&home, "busy", &provider, None, API_CLIENT).await;
    let session_id = daemon.session_id().await;
    send(
        &mut daemon.writer,
        json!({"type":"message","id":2,"content":"busy"}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), provider.first_started.notified())
        .await
        .unwrap();
    let hold = crate::turn_activity::global()
        .hold_new_turns_for(&[&session_id])
        .unwrap();
    daemon.queue_prompt(3, "waiting", "after_yield").await;
    let saved = crate::soft_interrupt_store::load(&session_id).unwrap();
    assert_eq!(saved.len(), 1);
    assert!(!saved[0].urgent);
    provider.finish_first.notify_one();
    until(&mut daemon.reader, |e| {
        matches!(e, ServerEvent::Done { id: 2 })
    })
    .await;
    drop(hold);
    daemon.stop().await;
}
