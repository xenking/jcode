// Tests for the onboarding rehearsal (Alt+5 restart, Cmd+5 toggle, and
// `/onboarding-sim`): the real first-run flow, run as if jcode were new.
//
// `include!`d into `crate::tui::app::tests`, so it shares the `create_test_app`
// harness and the onboarding type imports from the sibling includes.

use crossterm::event::{KeyCode, KeyModifiers};

/// Put a Gemini CLI login where the detector looks (`$JCODE_HOME/external`).
fn write_fake_gemini_cli_login() -> std::path::PathBuf {
    let path = crate::storage::user_home_path(".gemini/oauth_creds.json").unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, br#"{"access_token":"x","refresh_token":"y"}"#).unwrap();
    path
}

fn import_rows(app: &App) -> Vec<String> {
    match app.onboarding_phase() {
        Some(OnboardingPhase::Login {
            import: Some(review),
        }) => review
            .candidates
            .iter()
            .map(|c| c.provider_summary().to_string())
            .collect(),
        other => panic!("expected the import screen, got {other:?}"),
    }
}

#[test]
fn rehearsal_starts_the_real_first_run_flow_and_exits() {
    with_temp_jcode_home(|| {
        let mut app = create_test_app();
        assert!(!app.onboarding_sim_active());

        app.handle_key(KeyCode::Char('5'), KeyModifiers::SUPER)
            .unwrap();
        assert!(app.onboarding_sim_active(), "Cmd+5 should start it");
        assert!(app.onboarding_welcome_active());
        // Nothing to import in an empty home, so the real flow asks about
        // OpenAI, exactly like a brand-new user with no other tools.
        assert!(matches!(
            app.onboarding_phase(),
            Some(OnboardingPhase::LoginOpenAi {
                choice: crate::tui::OnboardingLoginChoice::OpenAi
            })
        ));

        // Keys reach the real handlers: l moves the highlight to "Claude".
        app.handle_key(KeyCode::Char('l'), KeyModifiers::NONE)
            .unwrap();
        assert!(matches!(
            app.onboarding_phase(),
            Some(OnboardingPhase::LoginOpenAi {
                choice: crate::tui::OnboardingLoginChoice::Claude
            })
        ));

        app.handle_key(KeyCode::Char('5'), KeyModifiers::SUPER)
            .unwrap();
        assert!(!app.onboarding_sim_active(), "Cmd+5 should stop it");
        assert!(app.onboarding_phase().is_none());
    });
}

#[test]
fn rehearsal_finds_logins_jcode_already_trusts() {
    with_temp_jcode_home(|| {
        write_fake_gemini_cli_login();
        crate::auth::gemini::trust_cli_auth_for_future_use().unwrap();
        // A real launch on this set-up machine offers nothing: jcode already
        // trusts the Gemini login.
        assert!(
            crate::external_auth::pending_external_auth_review_candidates()
                .unwrap()
                .is_empty()
        );

        // The rehearsal sees what a brand-new install would find.
        let mut app = create_test_app();
        app.start_onboarding_simulator();
        assert_eq!(import_rows(&app), vec!["Gemini".to_string()]);
    });
}

#[test]
fn rehearsal_keys_drive_the_real_import_summary() {
    with_temp_jcode_home(|| {
        write_fake_gemini_cli_login();
        let mut app = create_test_app();
        app.start_onboarding_simulator();

        use crate::tui::app::onboarding_flow::SummaryPill;
        let focused = |app: &App| match app.onboarding_phase() {
            Some(OnboardingPhase::Login {
                import: Some(review),
            }) if !review.choosing => {
                assert_eq!(
                    review.continue_focused,
                    review.summary_pill == SummaryPill::Continue
                );
                review.summary_pill
            }
            other => panic!("expected import summary, got {other:?}"),
        };
        assert_eq!(focused(&app), SummaryPill::Continue);
        for (key, pill) in [
            (KeyCode::Right, SummaryPill::ImportLess),
            (KeyCode::Down, SummaryPill::Telemetry),
            (KeyCode::Tab, SummaryPill::Serverless),
            (KeyCode::Right, SummaryPill::Continue),
            (KeyCode::Up, SummaryPill::Serverless),
            (KeyCode::Left, SummaryPill::Telemetry),
            (KeyCode::BackTab, SummaryPill::ImportLess),
        ] {
            app.handle_key(key, KeyModifiers::NONE).unwrap();
            assert_eq!(focused(&app), pill);
        }
        app.handle_key(KeyCode::Enter, KeyModifiers::NONE).unwrap();
        assert!(matches!(
            app.onboarding_phase(),
            Some(OnboardingPhase::Login { import: Some(review) }) if review.choosing
        ));
    });
}

#[test]
fn alt_5_restarts_the_rehearsal_from_a_pristine_first_screen() {
    with_temp_jcode_home(|| {
        let mut app = create_test_app();
        app.start_onboarding_simulator();
        app.handle_key(KeyCode::Char('l'), KeyModifiers::NONE)
            .unwrap();

        app.onboarding_import_in_progress = Some(std::time::Instant::now());
        app.onboarding_import_error = Some("stale import error".to_string());
        app.onboarding_import_failed_provider = Some("stale-provider".to_string());
        app.onboarding_pending_model_validation = Some(
            crate::tui::app::onboarding_flow::OnboardingPendingValidation::new(
                "stale-session".to_string(),
            ),
        );
        app.onboarding_auto_model_selection_active
            .store(true, std::sync::atomic::Ordering::Release);
        app.help_scroll = Some(4);
        app.model_status_scroll = Some(2);
        app.copy_selection_mode = true;
        app.copy_selection_dragging = true;

        app.handle_key(KeyCode::Char('5'), KeyModifiers::ALT)
            .unwrap();

        assert!(app.onboarding_sim_active());
        assert!(app.onboarding_preview_mode);
        assert!(matches!(
            app.onboarding_phase(),
            Some(OnboardingPhase::LoginOpenAi {
                choice: crate::tui::OnboardingLoginChoice::OpenAi
            })
        ));
        assert!(app.onboarding_import_in_progress.is_none());
        assert!(app.onboarding_import_error.is_none());
        assert!(app.onboarding_import_failed_provider.is_none());
        assert!(app.onboarding_pending_model_validation.is_none());
        assert!(app.help_scroll.is_none());
        assert!(app.model_status_scroll.is_none());
        assert!(!app.copy_selection_mode);
        assert!(!app.copy_selection_dragging);
        assert!(
            !app.onboarding_auto_model_selection_active
                .load(std::sync::atomic::Ordering::Acquire)
        );
    });
}

#[test]
fn altgr_5_does_not_start_onboarding_rehearsal() {
    let mut app = create_test_app();
    app.handle_key(
        KeyCode::Char('5'),
        KeyModifiers::CONTROL | KeyModifiers::ALT,
    )
    .unwrap();
    assert!(!app.onboarding_sim_active());
}

/// Loopback account API for the serverless sign-in page. Email verification
/// answers after `approve_after`, so a test can leave the flow while the
/// approval is still in flight.
struct FakeAccountApi {
    base: String,
    _thread: std::thread::JoinHandle<()>,
}

impl FakeAccountApi {
    fn spawn(approve_after: std::time::Duration) -> Self {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                let mut content_length = 0usize;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
                        break;
                    }
                    if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        content_length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; content_length];
                let _ = reader.read_exact(&mut body);
                let response = if request_line.contains("/auth/email/start") {
                    r#"{"login_token":"login-token","expires_in":600,"code_length":6}"#
                } else if request_line.contains("/auth/email/verify") {
                    std::thread::sleep(approve_after);
                    r#"{"api_key":"jk_late_approval","account_id":"acct","email":"late@example.com","tier":"free","status":"active"}"#
                } else {
                    r#"{"error":{"code":"not_found"}}"#
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                );
            }
        });
        Self {
            base,
            _thread: thread,
        }
    }
}

/// Type `email` on the serverless page, wait for the emailed code, and type it.
/// Leaves the code verification in flight.
fn serverless_submit_email_code(app: &mut App, email: &str) {
    app.begin_onboarding_flow();
    app.onboarding_open_serverless();
    app.handle_onboarding_serverless_key(KeyCode::Enter);
    for c in email.chars() {
        app.handle_onboarding_serverless_key(KeyCode::Char(c));
    }
    app.handle_onboarding_serverless_key(KeyCode::Enter);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !app.onboarding_tick_serverless() {
        assert!(
            std::time::Instant::now() < deadline,
            "the code was never sent"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    for c in "123456".chars() {
        app.handle_onboarding_serverless_key(KeyCode::Char(c));
    }
}

#[test]
fn serverless_sign_in_saves_approval_only_while_its_flow_is_current() {
    with_temp_jcode_home(|| {
        let api = FakeAccountApi::spawn(std::time::Duration::from_millis(300));
        let _env = EnvRestoreGuard::capture(["JCODE_API_BASE"]);
        crate::env::set_var("JCODE_API_BASE", &api.base);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let _runtime = runtime.enter();

        // Leave while the code is being verified: the late approval must not
        // become the saved Jcode account.
        let mut abandoned = create_test_app();
        serverless_submit_email_code(&mut abandoned, "late@example.com");
        abandoned.handle_onboarding_serverless_key(KeyCode::Esc);
        std::thread::sleep(std::time::Duration::from_millis(1200));
        abandoned.onboarding_tick_serverless();
        assert!(
            !crate::account_login::has_credentials(),
            "an abandoned sign-in saved its approval"
        );
        assert!(matches!(
            abandoned.onboarding_phase(),
            Some(OnboardingPhase::Serverless { .. })
        ));

        let mut current = create_test_app();
        serverless_submit_email_code(&mut current, "late@example.com");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !current.onboarding_tick_serverless() {
            assert!(
                std::time::Instant::now() < deadline,
                "the approval never arrived"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(crate::account_login::has_credentials());
        assert!(!matches!(
            current.onboarding_phase(),
            Some(OnboardingPhase::Serverless { .. })
        ));
    });
}
