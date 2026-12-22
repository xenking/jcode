use super::*;
use crate::auth::test_sandbox::AuthTestSandbox;
use tokio::sync::oneshot;

const LABEL: &str = "claude-otter";
const OLD: &str = "synthetic-old-grant";
const NEW: &str = "synthetic-new-grant";

fn tokens(access: &str, refresh: &str, live: bool) -> OAuthTokens {
    OAuthTokens {
        access_token: access.into(),
        refresh_token: refresh.into(),
        expires_at: if live {
            chrono::Utc::now().timestamp_millis() + 3_600_000
        } else {
            1
        },
        id_token: None,
        scopes: vec!["user:inference".into()],
    }
}

fn seed() -> Result<()> {
    save_claude_tokens_for_account(&tokens("expired-access", OLD, false), LABEL)
}

#[test]
fn claude_refresh_invalid_scope_detection_matches_anthropic_error() {
    let err = claude_refresh_error(
        400,
        r#"{"error":"invalid_scope","error_description":"The requested scope is invalid, unknown, or malformed."}"#,
    );
    assert!(
        err.downcast_ref::<ClaudeTokenEndpointError>()
            .unwrap()
            .scope_rejected
    );
    assert!(!err.to_string().contains("requested scope"));
    let nested = claude_refresh_error(400, r#"{"error":{"code":"invalid_scope"}}"#);
    assert!(
        nested
            .downcast_ref::<ClaudeTokenEndpointError>()
            .unwrap()
            .scope_rejected
    );
    let scope = claude_refresh_error(
        400,
        r#"{"error":"invalid_scope","error_description":"Invalid scope, not an invalid refresh token"}"#,
    );
    assert!(
        scope
            .downcast_ref::<ClaudeTokenEndpointError>()
            .unwrap()
            .scope_rejected
    );
}

fn claude_refresh_error(status: u16, body: &str) -> anyhow::Error {
    let status = reqwest::StatusCode::from_u16(status).unwrap();
    decode_claude_refresh_response(status, body.as_bytes())
        .err()
        .expect("expected refresh failure")
}

#[test]
fn claude_refresh_transient_or_quoted_errors_do_not_poison_cache() -> Result<()> {
    let _sandbox = AuthTestSandbox::new()?;
    for (status, body) in [
        (503, r#"{"error":"invalid_grant"}"#),
        (503, r#"{"error":"invalid_scope"}"#),
        (429, r#"{"error":"invalid_scope"}"#),
        (401, "<html>private invalid_grant invalid_scope</html>"),
        (400, r#"{"error":{"message":"quoted invalid_grant"}}"#),
        (
            400,
            r#"{"error":{"code":"temporarily_unavailable","message":"private: failed to check whether token has been revoked"}}"#,
        ),
        (400, r#"{"error":"invalid_scope""#),
        (
            403,
            r#"{"error":"access_denied","error_description":"private invalid_scope: scope is invalid"}"#,
        ),
        (200, r#"{"expires_in":"private invalid_grant"}"#),
    ] {
        let err = claude_refresh_error(status, body);
        let endpoint = err.downcast_ref::<ClaudeTokenEndpointError>();
        assert!(!endpoint.is_some_and(|e| e.scope_rejected || e.rejected));
        let message = format!("{err:#}");
        refresh_state::record_claude_refresh_failure("fake-refresh", &err, false)?;
        assert!(
            !refresh_state::refresh_token_is_known_rejected("claude", "fake-refresh"),
            "status {status}"
        );
        for text in [
            message,
            std::fs::read_to_string(refresh_state::status_path()?)?,
        ] {
            assert!(!text.contains("private") && !text.contains("fake-refresh"));
            assert!(!text.contains("invalid_grant") && !text.contains("invalid_scope"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn claude_refresh_guard_does_not_reject_stale_caller() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    seed()?;
    refresh_state::record_permanent_rejection("claude", OLD, "invalid_grant")?;
    let before = std::fs::read(refresh_state::status_path()?)?;
    let err = refresh_claude_tokens_for_account("unsent-cached-token", LABEL)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("previously rejected"));
    assert!(refresh_state::refresh_token_is_known_rejected(
        "claude", OLD
    ));
    assert!(!refresh_state::refresh_token_is_known_rejected(
        "claude",
        "unsent-cached-token"
    ));
    assert_eq!(std::fs::read(refresh_state::status_path()?)?, before);
    Ok(())
}

#[tokio::test]
async fn claude_refresh_cache_hit_is_not_a_successful_exchange() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    save_claude_tokens_for_account(&tokens("new-access", NEW, true), LABEL)?;
    let cached = refresh_claude_tokens_for_account(OLD, LABEL).await?;
    assert_eq!(cached.refresh_token, NEW);
    assert!(refresh_state::get("claude").is_none());
    Ok(())
}

#[tokio::test]
async fn claude_refresh_mock_server_receives_json() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    seed()?;
    let (port, handle) = super::super::tests::mock_token_server(
        200,
        r#"{"access_token":"at_refreshed","refresh_token":"rt_refreshed","expires_in":7200}"#,
    )
    .await;
    let result = refresh_with(OLD, LABEL, move |token, _| async move {
        exchange_at(
            &reqwest::Client::builder().no_proxy().build()?,
            &format!("http://127.0.0.1:{port}/v1/oauth/token"),
            &token,
        )
        .await
    })
    .await?;
    assert_eq!(result.access_token, "at_refreshed");
    assert_eq!(result.refresh_token, "rt_refreshed");
    assert_eq!(
        load_claude_tokens_for_account(LABEL)?.refresh_token,
        "rt_refreshed"
    );
    assert!(
        refresh_state::get("claude")
            .unwrap()
            .last_success_ms
            .is_some()
    );
    let (method, _, headers, body) = handle.await?;
    assert_eq!(method, "POST");
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    let body: serde_json::Value = serde_json::from_str(&body)?;
    assert_eq!(body["grant_type"], "refresh_token");
    assert_eq!(body["refresh_token"], OLD);
    assert_eq!(body["client_id"], claude::CLIENT_ID);
    assert_eq!(body["scope"], claude::REFRESH_SCOPES);
    Ok(())
}

#[tokio::test]
async fn claude_wire_rejection_fingerprints_only_the_grant_sent_to_anthropic() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    seed()?;
    let (port, endpoint) = super::super::tests::mock_token_server(
        400,
        r#"{"error":"invalid_grant","error_description":"private invalid_scope: synthetic-old-grant"}"#,
    )
    .await;
    let error = refresh_with("unsent-cached-token", LABEL, move |token, _| async move {
        exchange_at(
            &reqwest::Client::builder().no_proxy().build()?,
            &format!("http://127.0.0.1:{port}/token"),
            &token,
        )
        .await
    })
    .await
    .unwrap_err();
    assert!(error.to_string().contains("invalid_grant"));
    for text in [
        format!("{error:#}"),
        std::fs::read_to_string(refresh_state::status_path()?)?,
    ] {
        assert!(!text.contains("invalid_scope") && !text.contains("fallback"));
        assert!(!text.contains("private") && !text.contains(OLD));
    }
    let (method, _, _, body) = endpoint.await?;
    assert_eq!(method, "POST");
    let grant: serde_json::Value = serde_json::from_str(&body)?;
    assert_eq!(grant["refresh_token"], OLD);
    assert!(refresh_state::refresh_token_is_known_rejected(
        "claude", OLD
    ));
    assert!(!refresh_state::refresh_token_is_known_rejected(
        "claude",
        "unsent-cached-token"
    ));
    Ok(())
}

#[tokio::test]
async fn claude_server_error_does_not_reject_or_log_the_grant() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    seed()?;
    let body = format!(r#"{{"error":"invalid_grant","error_description":"{OLD}"}}"#);
    let (port, endpoint) = super::super::tests::mock_token_server(503, &body).await;
    let error = refresh_with(OLD, LABEL, move |token, _| async move {
        exchange_at(
            &reqwest::Client::builder().no_proxy().build()?,
            &format!("http://127.0.0.1:{port}/token"),
            &token,
        )
        .await
    })
    .await
    .unwrap_err();
    endpoint.await?;
    assert!(error.to_string().contains("503"));
    assert!(!error.to_string().contains(OLD));
    assert!(!refresh_state::refresh_token_is_known_rejected(
        "claude", OLD
    ));
    assert!(!std::fs::read_to_string(refresh_state::status_path()?)?.contains(OLD));
    Ok(())
}

#[tokio::test]
async fn claude_concurrent_login_wins_over_late_refresh_success_or_rejection() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    for result in [
        Ok(tokens("late-access", "late-refresh", true)),
        Err(ClaudeTokenEndpointError {
            status: reqwest::StatusCode::BAD_REQUEST,
            scope_rejected: false,
            rejected: true,
        }
        .into()),
    ] {
        seed()?;
        let result = refresh_with(OLD, LABEL, move |token, _| async move {
            assert_eq!(token, OLD);
            save_claude_tokens_for_account(&tokens("new-login", NEW, true), LABEL)?;
            result
        })
        .await?;
        assert_eq!(result.access_token, "new-login");
        assert_eq!(load_claude_tokens_for_account(LABEL)?.refresh_token, NEW);
        assert!(!refresh_state::status_path()?.exists());
    }
    Ok(())
}

#[tokio::test]
async fn claude_cancelled_caller_does_not_lose_a_rotated_token() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    seed()?;
    let (sent, accepted) = oneshot::channel();
    let (finished, response) = oneshot::channel();
    let caller = tokio::spawn(refresh_with(OLD, LABEL, move |token, _| async move {
        assert_eq!(token, OLD);
        sent.send(()).unwrap();
        response.await?;
        Ok(tokens("rotated-access", NEW, true))
    }));
    accepted.await?;
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    finished.send(()).unwrap();
    let actual = refresh_with(OLD, LABEL, |_, _| async {
        panic!("rotation must have survived cancellation of its caller")
    })
    .await?;
    assert_eq!(actual.refresh_token, NEW);
    assert_eq!(
        load_claude_tokens_for_account(LABEL)?.access_token,
        "rotated-access"
    );
    Ok(())
}

#[tokio::test]
async fn claude_test_process_can_reuse_but_cannot_rotate_stored_grants() -> Result<()> {
    let _home = AuthTestSandbox::new()?;
    let _daemon = claim_claude_daemon_refresh();
    seed()?;
    let error = refresh_claude_tokens_for_account(OLD, LABEL)
        .await
        .unwrap_err();
    assert!(error.is::<ClaudeRefreshDeferred>());
    assert!(!refresh_state::status_path()?.exists());

    refresh_state::record_permanent_rejection("claude", OLD, "invalid_grant")?;
    save_claude_tokens_for_account(&tokens("replacement-access", NEW, true), LABEL)?;
    let result = refresh_claude_tokens_for_account(OLD, LABEL).await?;
    assert_eq!(result.refresh_token, NEW);
    assert!(!refresh_state::refresh_token_is_known_rejected(
        "claude", NEW
    ));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn claude_symlinked_login_cannot_consume_its_owners_refresh_token() -> Result<()> {
    let home = AuthTestSandbox::new()?;
    seed()?;
    let link = home.root().join("auth.json");
    let external = tempfile::tempdir()?;
    let owner = external.path().join("auth.json");
    std::fs::rename(&link, &owner)?;
    std::os::unix::fs::symlink(&owner, &link)?;
    assert!(
        claude_auth::update_account_profile(LABEL, Some("probe@example.invalid".into())).is_err()
    );
    assert!(std::fs::symlink_metadata(&link)?.file_type().is_symlink());
    let error = refresh_with(OLD, LABEL, |_, _| async {
        panic!("a borrowed token must never reach the endpoint")
    })
    .await
    .unwrap_err();
    assert!(error.is::<ClaudeRefreshDeferred>());
    assert_eq!(std::fs::read_link(link)?, owner);
    assert!(!refresh_state::status_path()?.exists());
    Ok(())
}

#[tokio::test]
async fn claude_independent_processes_share_one_refresh_transaction() -> Result<()> {
    let home = AuthTestSandbox::new()?;
    seed()?;
    let mut child = tokio::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "auth::oauth::claude_refresh::tests::claude_refresh_process_helper",
            "--ignored",
        ])
        .env("JCODE_HOME", home.root())
        .env("JCODE_TEST_SESSION", "1")
        .env("JCODE_CLAUDE_TEST_CHILD", "1")
        .kill_on_drop(true)
        .spawn()?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !home.root().join("grant-sent").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;

    let contender = refresh_with(OLD, LABEL, |_, _| async {
        panic!("a second process must wait for the first process's rotation")
    });
    tokio::pin!(contender);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut contender)
            .await
            .is_err()
    );
    std::fs::write(home.root().join("reply-ready"), b"1")?;
    assert!(
        tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await??
            .success()
    );
    assert_eq!(contender.await?.refresh_token, NEW);
    Ok(())
}

#[tokio::test]
#[ignore = "invoked by the cross-process test"]
async fn claude_refresh_process_helper() -> Result<()> {
    ensure!(jcode_env::var_os("JCODE_CLAUDE_TEST_CHILD").is_some());
    let home = crate::storage::jcode_dir()?;
    let actual = refresh_with(OLD, LABEL, move |token, _| async move {
        assert_eq!(token, OLD);
        std::fs::write(home.join("grant-sent"), b"1")?;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !home.join("reply-ready").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok(tokens("child-rotated-access", NEW, true))
    })
    .await?;
    assert_eq!(actual.refresh_token, NEW);
    Ok(())
}
