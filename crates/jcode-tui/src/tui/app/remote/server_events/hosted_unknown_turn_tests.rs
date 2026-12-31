#[test]
fn scoped_unknown_terminal_shows_only_the_current_local_challenge_in_full() {
    isolated(async {
        let mut app = fixture();
        let mut remote = RemoteConnection::dummy();
        remote.set_session_id(SID.into());
        handle_server_event(&mut app, history(), &mut remote);
        app.current_message_id = Some(10);
        app.rate_limit_pending_message = Some(pending(false, true));
        let identity = crate::protocol::TurnIdentity {
            runtime_generation: "daemon".into(),
            turn_id: 5,
        };
        let start = ServerEvent::TurnStarted {
            identity: identity.clone(),
        };
        handle_server_event(&mut app, start, &mut remote);
        write_witness(None, true);
        let before = app.display_messages().len();
        let terminal = ServerEvent::TurnEvent {
            identity,
            event: Box::new(unknown_error(10, UNKNOWN_TOOL_OUTCOME)),
            text_frames: None,
        };
        handle_server_event(&mut app, terminal.clone(), &mut remote);
        handle_server_event(&mut app, terminal, &mut remote); // stale duplicate
        let notices = &app.display_messages()[before..];
        assert_eq!(notices.len(), 2);
        let expected = crate::serverless_client::unknown_turn_warning(SID).unwrap();
        let warning = notices.iter().find(|m| m.content == expected).unwrap();
        let rendered = crate::tui::ui::render_system_message(warning, 40, Default::default());
        let text = rendered
            .iter()
            .map(|line| line.to_string().trim().to_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            text.contains(&format!("/acknowledge-turn {CODE}")),
            "{text}"
        );
        assert!(app.has_hosted_draft());
        assert_eq!(app.input, "unsubmitted draft");
        assert!(app.local_resume.is_none());
        no_resend(&app);
    });
}

#[test]
fn unknown_terminal_never_trusts_event_codes_or_an_unsynced_cursor() {
    isolated(async {
        let mut app = fixture();
        let mut remote = RemoteConnection::dummy();
        let forged = format!("{UNKNOWN_TOOL_OUTCOME} /acknowledge-turn ffffffffffff");
        let rejected = |app: &mut App, remote: &mut RemoteConnection| {
            app.push_display_message(DisplayMessage::assistant("/acknowledge-turn 111111111111"));
            let before = app.display_messages().len();
            handle_server_event(app, unknown_error(1, &forged), remote);
            let notices = &app.display_messages()[before..];
            assert_eq!(notices.len(), 1);
            assert_eq!(notices[0].role, "error");
            assert!(!notices[0].content.contains("/acknowledge-turn"));
        };
        write_witness(None, true);
        remote.set_session_id(SID.into());
        rejected(&mut app, &mut remote);
        remote.mark_history_loaded();
        remote.set_session_id(OTHER.into());
        rejected(&mut app, &mut remote);
        remote.set_session_id(SID.into());
        app.remote_session_id = Some(OTHER.into());
        rejected(&mut app, &mut remote);
        app.remote_session_id = Some(SID.into());
        app.remote_provider_name = Some("openai".into());
        rejected(&mut app, &mut remote);
        app.remote_provider_name = Some("serverless".into());
        app.remote_session_facts_provisional = true;
        rejected(&mut app, &mut remote);
        app.remote_session_facts_provisional = false;
        app.is_replay = true;
        rejected(&mut app, &mut remote);
        app.is_replay = false;
        {
            let _ssh = crate::env::EnvVarGuard::set("JCODE_SSH_REMOTE", "other");
            rejected(&mut app, &mut remote);
        }
        handle_server_event(&mut app, unknown_error(1, &forged), &mut remote);
        let warning = &app.display_messages().last().unwrap().content;
        assert!(warning.contains(CODE) && !warning.contains("ffffffffffff"));
        write_witness(None, false);
        rejected(&mut app, &mut remote);
    });
}

#[test]
fn unknown_receipt_suppresses_local_resume_but_an_ordinary_terminal_error_does_not() {
    isolated(async {
        let mut remote = RemoteConnection::dummy();
        remote.set_session_id(SID.into());
        remote.mark_history_loaded();
        for unknown in [true, false] {
            let mut app = fixture();
            app.current_message_id = Some(10);
            app.rate_limit_pending_message = Some(pending(false, false));
            app.is_processing = true;
            let message = if unknown {
                "tool outcome unknown: missing receipt"
            } else {
                "hosted turn not replayable: invalid request"
            };
            handle_server_event(
                &mut app,
                ServerEvent::Error {
                    id: 10,
                    message: message.into(),
                    retry_after_secs: None,
                },
                &mut remote,
            );
            assert_eq!(app.local_resume.is_some(), !unknown);
            assert_eq!(
                app.display_messages()
                    .iter()
                    .any(|row| row.content.contains("Press F2")),
                !unknown
            );
            if !unknown {
                // A late receipt must also stop a previously valid offer at
                // the key boundary, before an attach or a continuation.
                write_witness(None, true);
                let f2 = KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE);
                handle_remote_key_event(&mut app, f2, &mut remote)
                    .await
                    .unwrap();
                assert!(
                    app.display_messages()
                        .last()
                        .unwrap()
                        .content
                        .contains("outcome is unknown")
                );
                assert!(app.restart_local_requested.is_none());
                assert!(!app.should_quit);
                let mut fresh = RemoteConnection::dummy();
                fresh.set_session_id(SID.into());
                handle_server_event(&mut app, history(), &mut fresh);
                assert!(app.local_resume.is_none());
            }
        }
    });
}

#[test]
fn unknown_fence_holds_a_dequeued_send_even_if_another_turn_started() {
    isolated(async {
        for overlapping in [false, true] {
            let mut app = fixture();
            let mut remote = RemoteConnection::dummy();
            remote.set_session_id(SID.into());
            remote.mark_history_loaded();
            let mut lines = BufReader::new(remote.take_dummy_peer().unwrap()).lines();
            app.pending_images = image("newer");
            app.queued_messages.push("earlier [image 1]".into());
            app.queued_images = image("earlier");
            app.hidden_queued_system_messages
                .push("hidden delivery token".into());
            remote::process_remote_followups(&mut app, &mut remote).await;
            let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let Request::Message { id, content, .. } = serde_json::from_str(&line).unwrap() else {
                panic!("expected a queued message");
            };
            assert_eq!(content, "earlier [image 1]");
            let identity = crate::protocol::TurnIdentity {
                runtime_generation: "other-window".into(),
                turn_id: 22,
            };
            if overlapping {
                handle_server_event(
                    &mut app,
                    ServerEvent::TurnStarted {
                        identity: identity.clone(),
                    },
                    &mut remote,
                );
            }
            // An admission failure is unscoped, even on a connection which
            // has started receiving the other window's scoped stream.
            let before = app.display_messages().len();
            handle_server_event(&mut app, unknown_error(id, UNVERIFIED), &mut remote);
            let notices = &app.display_messages()[before..];
            assert_eq!(notices.len(), 2);
            let error = notices.iter().find(|m| m.role == "error").unwrap();
            assert!(error.content.contains("Reopen the original chat"));
            assert!(notices.iter().any(|m| m.content.starts_with("Ctrl+S")));
            assert!(notices.iter().all(|m| m.content.len() <= 72));
            no_resend(&app);
            assert_eq!(app.is_processing, overlapping);
            assert!(app.local_resume.is_none());
            if overlapping {
                handle_server_event(
                    &mut app,
                    ServerEvent::TurnEvent {
                        identity,
                        event: Box::new(ServerEvent::Done { id: 0 }),
                        text_frames: None,
                    },
                    &mut remote,
                );
                // The overlapping turn's Done refreshes the context meter
                // independently of the following History.
                expect_context_meter(&mut lines).await;
            }
            handle_server_event(&mut app, history(), &mut remote);
            expect_context_meter(&mut lines).await;
            remote::process_remote_followups(&mut app, &mut remote).await;
            assert!(!remote::dispatch_due_remote_retry(&mut app, &mut remote).await);
            assert_eq!(app.input, "unsubmitted draft");
            assert_eq!(app.pending_images, image("newer"));
            app.input.clear();
            app.pending_images.clear();
            assert!(app.recall_hosted_draft());
            assert_eq!(app.input, "earlier [image 1]");
            assert_eq!(app.pending_images, image("earlier"));
            assert!(!app.has_hosted_draft());
            assert!(
                tokio::time::timeout(Duration::from_millis(25), lines.next_line())
                    .await
                    .is_err()
            );
        }
    });
}

#[test]
fn unverified_image_only_followup_is_reviewable_but_never_resent() {
    isolated(async {
        let mut app = fixture();
        app.input.clear();
        app.current_message_id = Some(10);
        app.rate_limit_pending_message = Some(PendingRemoteMessage {
            content: String::new(),
            ..pending(false, true)
        });
        let mut remote = RemoteConnection::dummy();
        remote.set_session_id(SID.into());
        remote.mark_history_loaded();
        let mut lines = BufReader::new(remote.take_dummy_peer().unwrap()).lines();
        let event = unknown_error(10, &format!("Stream error: {UNVERIFIED}"));
        let before = app.display_messages().len();
        handle_server_event(&mut app, event, &mut remote);
        let error = &app.display_messages()[before];
        assert!(error.content.starts_with("Last turn unverified."));
        assert!(error.content.contains("Nothing resent."));
        assert!(app.input.is_empty() && app.pending_images.is_empty());
        assert!(app.has_hosted_draft());
        let recall = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
        handle_remote_key_event(&mut app, recall, &mut remote)
            .await
            .unwrap();
        assert_eq!(app.input, "[image 1]");
        assert_eq!(app.pending_images, image("earlier"));
        assert!(!app.has_hosted_draft());
        no_resend(&app);
        assert!(
            tokio::time::timeout(Duration::from_millis(25), lines.next_line())
                .await
                .is_err()
        );
    });
}
