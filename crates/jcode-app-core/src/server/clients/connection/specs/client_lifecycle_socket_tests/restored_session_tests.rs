#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_pinned_skill_does_not_start_a_turn_but_pending_work_recovers() {
    check_restored_session(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_stopped_session_allows_only_the_next_explicit_send() {
    check_restored_session(true).await;
}

async fn check_restored_session(stopped_case: bool) {
    use crate::server::reload_recovery;
    use crate::session::{Session, SessionStatus, StoredDisplayRole};
    use serde_json::json;

    let _lock = crate::storage::lock_test_env();
    let home = IsolatedReloadRecoveryEnv::new();
    let skill = home._home.path().join(".jcode/skills/restore-probe");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: restore-probe\ndescription: Restore test\n---\n\nStay concise.\n",
    )
    .unwrap();
    let provider = TerminalSocketProvider::default();
    provider.finish_first.notify_one();
    let socket = home._runtime.path().join("pinned-restore.sock");
    let server = crate::server::Server::new_with_paths(
        Arc::new(provider.clone()),
        socket.clone(),
        home._runtime.path().join("pinned-debug.sock"),
    );
    let runtime = server.runtime();
    let daemon = runtime.spawn_main_accept_loop(crate::transport::Listener::bind(&socket).unwrap());
    let recovery = crate::server::recovery_owner::RecoveryOwner::new(&server.handles);

    for (role, content, should_resume) in [
        (
            Role::Assistant,
            ContentBlock::Text {
                text: "Finished".into(),
                cache_control: None,
            },
            false,
        ),
        (
            Role::User,
            ContentBlock::Text {
                text: "Pending prompt".into(),
                cache_control: None,
            },
            true,
        ),
        (
            Role::User,
            ContentBlock::Text {
                text: "Stopped before reload".into(),
                cache_control: None,
            },
            false,
        ),
        (
            Role::Assistant,
            ContentBlock::ToolUse {
                id: "pending-call".into(),
                name: "test-unknown-tool".into(),
                input: json!({}),
                thought_signature: None,
            },
            true,
        ),
    ] {
        let stopped = role == Role::User && !should_resume;
        if stopped_case != stopped {
            continue;
        }
        let before = provider.calls.load(Ordering::SeqCst);
        let mut session = Session::create(None, None);
        session.apply_workspace(crate::session::Workspace {
            working_dir: Some(home._home.path().to_string_lossy().into_owned()),
            ..session.workspace()
        });
        session.set_pinned_skill_names(vec!["restore-probe".into()]);
        if role == Role::Assistant {
            session.add_message(
                Role::User,
                vec![ContentBlock::Text {
                    text: "Original request".into(),
                    cache_control: None,
                }],
            );
        }
        session.add_message(role, vec![content]);
        assert_eq!(session.status(), SessionStatus::Active);
        session.save().unwrap();
        let id = session.id().to_owned();
        if stopped {
            drop(crate::turn_activity::global().stop(&id).unwrap());
        } else if should_resume {
            reload_recovery::persist_intent(
                "pinned-skill-reload",
                &id,
                reload_recovery::ReloadRecoveryRole::InterruptedPeer,
                crate::tool::selfdev::ReloadRecoveryDirective {
                    reconnect_notice: None,
                    continuation_message: "Continue the interrupted turn".into(),
                },
                "test running turn captured by reload",
            )
            .unwrap();
        }
        let mut saw_stopped_history = false;

        let (reader, mut writer) = crate::transport::Stream::connect(&socket)
            .await
            .unwrap()
            .into_split();
        writer
            .write_all(
                format!(
                    "{}\n{}\n",
                    json!({"type":"subscribe","id":10,"working_dir":home._home.path()}),
                    json!({"type":"resume_session","id":1,"session_id":id})
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut reader = BufReader::new(reader);
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).await.unwrap() > 0);
                let event: ServerEvent = serde_json::from_str(&line).unwrap();
                match event {
                    ServerEvent::Done { id: 1 } => break,
                    ServerEvent::History {
                        was_interrupted,
                        reload_recovery,
                        session_id,
                        ..
                    } if stopped && session_id == id => {
                        assert_ne!(was_interrupted, Some(true));
                        assert!(reload_recovery.is_none());
                        saw_stopped_history = true;
                    }
                    ServerEvent::Error {
                        id: 1 | 10,
                        message,
                        ..
                    } => panic!("resume failed: {message}"),
                    _ => {}
                }
            }
        })
        .await
        .expect("resume did not finish");

        let agent = server
            .handles
            .sessions
            .snapshot()
            .await
            .get(&id)
            .unwrap()
            .clone();
        {
            let mut agent = agent.lock().await;
            agent.set_memory_enabled(false);
            let last = agent.iter_messages().last().unwrap();
            assert_eq!(last.display_role, Some(StoredDisplayRole::System));
            assert!(last.content.iter().any(|block| matches!(block,
                ContentBlock::Text { text, .. } if text.contains("# Active Skill") && text.contains("Stay concise."))));
        }
        assert_eq!(
            reload_recovery::peek_for_session(&id).unwrap().is_some(),
            should_resume,
            "a skill announcement must neither start work nor hide an unfinished turn"
        );
        let work = recovery.reconcile_once().await;
        if should_resume {
            let cancellation = runtime.cancellation_token().child_token();
            let _stop = cancellation.clone().drop_guard();
            recovery.clone().spawn(cancellation, work);
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).await.unwrap() > 0);
                    let event: ServerEvent = serde_json::from_str(&line).unwrap();
                    match turn_payload(event) {
                        ServerEvent::Done { id: 0 } => break,
                        ServerEvent::Error { id: 0, message, .. } => {
                            panic!("recovery failed: {message}")
                        }
                        _ => {}
                    }
                }
                crate::turn_activity::global().wait_until_idle(&id).await;
            })
            .await
            .expect("pending work must complete after attach");
        } else {
            assert!(work.tasks.is_empty() && work.pending.is_empty());
        }
        let after = provider.calls.load(Ordering::SeqCst);
        if should_resume {
            assert!(after > before, "unfinished turn never reached the provider");
            let session = Session::load(&id).unwrap();
            assert!(session.iter_messages().last().is_some_and(|last| {
                last.role == Role::Assistant && last.content.iter().any(|block| {
                    matches!(block, ContentBlock::Text { text, .. } if text == "completed")
                })
            }));
        } else {
            assert_eq!(
                after,
                before,
                "restoring a finished or stopped turn contacted the provider: {:?}",
                provider.messages.lock().unwrap()
            );
        }
        if stopped {
            assert!(saw_stopped_history);
            assert!(crate::turn_activity::session_is_stopped(&id));
            writer
                .write_all(
                    format!(
                        "{}\n",
                        json!({"type":"message", "id":42, "content":"explicit new prompt"})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).await.unwrap() > 0);
                    match serde_json::from_str::<ServerEvent>(&line).unwrap() {
                        ServerEvent::Done { id: 42 } => break,
                        ServerEvent::Error {
                            id: 42, message, ..
                        } => panic!("explicit send failed: {message}"),
                        _ => {}
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(provider.calls.load(Ordering::SeqCst), before + 1);
            assert!(!crate::turn_activity::session_is_stopped(&id));
        }
    }

    runtime.shutdown().await;
    daemon.await.unwrap();
}
