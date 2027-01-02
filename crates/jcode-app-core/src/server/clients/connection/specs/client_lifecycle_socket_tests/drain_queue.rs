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
    for (id, name) in [(2, "first"), (3, "second")] {
        if mode == "message" {
            send(
                &mut daemon.writer,
                json!({"type":"message","id":id,"client_id":name,"content":format!("{name} prompt")}),
            )
            .await;
            until(
                &mut daemon.reader,
                |e| matches!(e, ServerEvent::QueuedPrompts { id: got, .. } if *got == id),
            )
            .await;
        } else {
            daemon.queue_prompt(id, name, mode).await;
        }
    }
    daemon.stop().await;
    drop(drain);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    session_id
}

#[tokio::test]
async fn prompts_queued_for_an_idle_session_during_a_drain_run_once_after_the_restart() {
    let _lock = crate::storage::lock_test_env();
    for (mode, client_name) in [
        ("message", API_CLIENT),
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
        if mode == "queue" {
            tokio::time::timeout(
                Duration::from_secs(5),
                until(&mut daemon.reader, |e| {
                    matches!(e, ServerEvent::Done { id: 0 })
                }),
            )
            .await
            .expect("each FIFO prompt completes its own turn");
        }
        let turns = provider.messages.lock().unwrap().clone();
        assert_eq!(
            turns.len(),
            if mode == "queue" { 2 } else { 1 },
            "{mode}: {turns:?}"
        );
        if mode == "queue" {
            assert!(!turns[0].join("\n").contains("second prompt"));
        }
        let text = turns.last().unwrap().join("\n");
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

async fn run_turn_until_drain(
    home: &IsolatedReloadRecoveryEnv,
    provider: &TerminalSocketProvider,
) -> (Daemon, String, crate::turn_activity::NewTurnHold) {
    let mut daemon = Daemon::start(home, "old", provider, None, API_CLIENT).await;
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
    (daemon, session_id, hold)
}

#[tokio::test]
async fn a_prompt_queued_behind_the_last_turn_of_a_drain_runs_first_after_the_restart() {
    let _lock = crate::storage::lock_test_env();
    for queue_later in [false, true] {
        let home = isolated_home();
        let old_provider = TerminalSocketProvider::default();
        let (mut daemon, session_id, hold) = run_turn_until_drain(&home, &old_provider).await;
        daemon.queue_prompt(3, "earlier", "queue").await;
        old_provider.finish_first.notify_one();
        until(&mut daemon.reader, |e| {
            matches!(e, ServerEvent::Done { id: 2 })
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        if queue_later {
            daemon.queue_prompt(4, "later", "queue").await;
        }
        daemon.stop().await;
        drop(hold);
        assert_eq!(old_provider.calls.load(Ordering::SeqCst), 1);

        let provider = TerminalSocketProvider::default();
        let mut daemon =
            Daemon::start(&home, "new", &provider, Some(&session_id), API_CLIENT).await;
        tokio::time::timeout(Duration::from_secs(5), provider.first_started.notified())
            .await
            .expect("the prompt behind the finished turn must start by itself");
        provider.finish_first.notify_one();
        until(&mut daemon.reader, |e| {
            matches!(e, ServerEvent::Done { id: 0 })
        })
        .await;
        if queue_later {
            tokio::time::timeout(
                Duration::from_secs(5),
                until(&mut daemon.reader, |e| {
                    matches!(e, ServerEvent::Done { id: 0 })
                }),
            )
            .await
            .expect("each FIFO prompt completes its own turn");
        }
        let turns = provider.messages.lock().unwrap().clone();
        assert_eq!(turns.len(), 1 + usize::from(queue_later), "{turns:?}");
        assert!(!turns[0].join("\n").contains("later prompt"));
        let text = turns.last().unwrap().join("\n");
        assert_eq!(text.matches("earlier prompt").count(), 1, "{text}");
        assert_eq!(
            text.matches("later prompt").count(),
            usize::from(queue_later),
            "{text}"
        );
        if queue_later {
            assert!(
                text.find("earlier prompt") < text.find("later prompt"),
                "{text}"
            );
        }
        daemon.stop().await;
    }
}

#[tokio::test]
async fn update_parks_a_fresh_send_without_releasing_failed_fifo_work() {
    let _lock = crate::storage::lock_test_env();
    for mode in ["message", "queue"] {
        let home = isolated_home();
        let provider = TerminalSocketProvider::default();
        provider.reject_first.store(true, Ordering::SeqCst);
        let (mut daemon, session, hold) = run_turn_until_drain(&home, &provider).await;
        daemon.queue_prompt(3, "waiting", "queue").await;
        provider.finish_first.notify_one();
        until(&mut daemon.reader, |e| {
            matches!(e, ServerEvent::Error { id: 2, .. })
        })
        .await;
        crate::turn_activity::global()
            .wait_until_idle(&session)
            .await;
        if mode == "message" {
            send(
                &mut daemon.writer,
                json!({"type":"message","id":4,"content":"fresh prompt","client_id":"fresh"}),
            )
            .await;
            until(&mut daemon.reader, |e| {
                matches!(e, ServerEvent::QueuedPrompts { id: 4, .. })
            })
            .await;
        } else {
            daemon.queue_prompt(4, "fresh", mode).await;
        }
        daemon.queue_prompt(5, "later", "queue").await;
        daemon.stop().await;
        drop(hold);
        let stored = crate::soft_interrupt_store::load(&session).unwrap();
        assert_eq!(stored.len(), 3);
        assert_eq!(
            stored
                .iter()
                .map(|m| (m.content.as_str(), m.starts_after_stop()))
                .collect::<Vec<_>>(),
            [
                ("fresh prompt", true),
                ("later prompt", true),
                ("waiting prompt", false)
            ],
            "{mode}"
        );
        let next = TerminalSocketProvider::default();
        let daemon = Daemon::start(&home, "restart", &next, Some(&session), API_CLIENT).await;
        tokio::time::timeout(Duration::from_secs(5), next.first_started.notified())
            .await
            .unwrap();
        let sent = next.messages.lock().unwrap()[0].join("\n");
        assert!(
            sent.contains("fresh prompt")
                && !sent.contains("waiting prompt")
                && !sent.contains("later prompt"),
            "{sent}"
        );
        next.finish_first.notify_one();
        daemon.stop().await;
    }
}

#[tokio::test]
async fn a_prompt_queued_behind_a_cancelled_turn_of_a_drain_waits_after_the_restart() {
    let _lock = crate::storage::lock_test_env();
    let home = isolated_home();
    let old_provider = TerminalSocketProvider::default();
    let (mut daemon, session_id, hold) = run_turn_until_drain(&home, &old_provider).await;
    daemon.queue_prompt(3, "waiting", "queue").await;
    send(&mut daemon.writer, json!({"type":"cancel","id":4})).await;
    until(&mut daemon.reader, |e| {
        matches!(e, ServerEvent::Interrupted)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    daemon.stop().await;
    drop(hold);

    let provider = TerminalSocketProvider::default();
    let daemon = Daemon::start(&home, "new", &provider, Some(&session_id), API_CLIENT).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    let saved = crate::soft_interrupt_store::load(&session_id).unwrap();
    assert_eq!(saved.len(), 1);
    assert!(!saved[0].urgent);
    daemon.stop().await;
}

#[tokio::test]
async fn reading_a_recovered_queue_does_not_send_unarmed_messages() {
    recovered_queue_stays_held(None).await;
}

#[tokio::test]
async fn cancelling_or_saving_a_recovered_edit_keeps_fifo_prompts_held() {
    for save in [false, true] {
        recovered_queue_stays_held(Some(save)).await;
    }
}

async fn recovered_queue_stays_held(edit: Option<bool>) {
    let _lock = crate::storage::lock_test_env();
    let home = isolated_home();
    let id = queue_two_prompts_while_draining(&home, "queue", API_CLIENT).await;
    // A failed turn leaves the next FIFO inputs on disk without handoff eligibility.
    let mut saved = crate::soft_interrupt_store::load(&id).unwrap();
    for message in &mut saved {
        message.urgent = false;
    }
    crate::soft_interrupt_store::overwrite(&id, &saved).unwrap();

    let provider = TerminalSocketProvider::default();
    let mut daemon = Daemon::start(&home, "new", &provider, Some(&id), API_CLIENT).await;
    send(
        &mut daemon.writer,
        json!({"type":"get_queued_prompts","id":8}),
    )
    .await;
    until(
        &mut daemon.reader,
        |e| matches!(e, ServerEvent::QueuedPrompts { id: 8, prompts } if prompts.len() == 2),
    )
    .await;
    if let Some(save) = edit {
        let editing = |id, value| {
            json!({
                "type":"set_queued_prompt_editing", "id":id, "client_id":"test",
                "prompt_id":"first", "editing":value,
            })
        };
        send(&mut daemon.writer, editing(9, true)).await;
        until(&mut daemon.reader, |e| {
            matches!(e, ServerEvent::Ack { id: 9 })
        })
        .await;
        if save {
            send(
                &mut daemon.writer,
                json!({
                    "type":"edit_queued_prompt", "id":10, "client_id":"test",
                    "prompt_id":"first", "content":"edited",
                }),
            )
            .await;
            until(&mut daemon.reader, |e| {
                matches!(e, ServerEvent::QueuedPromptEdited { id: 10, .. })
            })
            .await;
        } else {
            send(&mut daemon.writer, editing(10, false)).await;
            until(&mut daemon.reader, |e| {
                matches!(e, ServerEvent::Ack { id: 10 })
            })
            .await;
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0, "save: {edit:?}");
    let stored = crate::soft_interrupt_store::load(&id).unwrap();
    assert_eq!(stored.len(), 2);
    assert_eq!(
        stored[0].content,
        if edit == Some(true) {
            "edited"
        } else {
            "first prompt"
        }
    );
    daemon.stop().await;
}

#[tokio::test]
async fn held_message_rejects_unknown_skill_but_keeps_existing_session_pin() {
    let _lock = crate::storage::lock_test_env();
    let home = isolated_home();
    let mut session = crate::session::Session::create(None, None);
    session.apply_workspace(crate::session::Workspace {
        working_dir: Some(home._home.path().to_string_lossy().into_owned()),
        ..session.workspace()
    });
    session.set_pinned_skill_names(vec!["previous-pin".into()]);
    session.save().unwrap();
    let provider = TerminalSocketProvider::default();
    let mut daemon = Daemon::start(&home, "skill", &provider, Some(session.id()), API_CLIENT).await;
    let drain = crate::turn_activity::global().close_admission().unwrap();
    for (id, name) in [(2, "unknown-skill"), (3, "previous-pin")] {
        send(
            &mut daemon.writer,
            json!({"type":"message","id":id,"active_skill":name,"content":"held with a skill"}),
        )
        .await;
        let reply=until(&mut daemon.reader, |e|
            matches!(e, ServerEvent::Error{id: got,..} | ServerEvent::QueuedPrompts{id: got,..} if *got==id)
        ).await;
        assert_eq!(
            matches!(reply, ServerEvent::Error { .. }),
            id == 2,
            "{reply:?}"
        );
    }
    let pending = crate::soft_interrupt_store::load(session.id()).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].active_skill.as_deref(), Some("previous-pin"));
    drop(drain);
    tokio::time::timeout(Duration::from_secs(5), provider.first_started.notified())
        .await
        .unwrap();
    provider.finish_first.notify_one();
    until(&mut daemon.reader, |e| {
        matches!(e, ServerEvent::Done { id: 0 })
    })
    .await;
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert!(
        crate::soft_interrupt_store::load(session.id())
            .unwrap()
            .is_empty()
    );
    daemon.stop().await;
}
