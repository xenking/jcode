use super::*;
use crate::auth::account_names::{NameBook, set_name, set_org};
use anyhow::anyhow;

fn tokens(access: &str) -> OAuthTokens {
    OAuthTokens {
        access_token: access.into(),
        refresh_token: format!("{access}-refresh"),
        expires_at: 2,
        id_token: None,
        scopes: Vec::new(),
    }
}

fn profile(account: &str, email: &str, org: &str, org_name: &str) -> serde_json::Value {
    serde_json::json!({
        "account": {"uuid": account, "email": email},
        "organization": {
            "uuid": org,
            "name": org_name,
            "organization_type": "claude_max",
            "rate_limit_tier": "default_claude_max_20x"
        }
    })
}

/// One Claude login against a profile endpoint answering `status` with `body`.
async fn login_with(
    access: &str,
    planned: &str,
    named: bool,
    status: u16,
    body: &str,
) -> Result<SavedLogin> {
    let (port, _server) = mock_token_server(status, body).await;
    let url = format!("http://127.0.0.1:{port}/api/oauth/profile");
    save_claude_login_at_url(&tokens(access), planned, named, &url).await
}

async fn login(access: &str, planned: &str, profile: serde_json::Value) -> Result<String> {
    Ok(login_with(access, planned, true, 200, &profile.to_string())
        .await?
        .label)
}

fn new_label() -> Result<String> {
    claude_auth::login_target_label(Some("new"))
}

fn stored(label: &str) -> Result<claude_auth::AnthropicAccount> {
    claude_auth::list_accounts()?
        .into_iter()
        .find(|account| account.label == label)
        .ok_or_else(|| anyhow!("{label} is not stored"))
}

#[tokio::test]
async fn a_claude_login_already_stored_renews_its_account_and_keeps_its_name() -> Result<()> {
    let _lock = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _home = EnvVarGuard::set("JCODE_HOME", temp.path());
    let fox = profile("acct-1", "me@example.invalid", "org-1", "Personal");

    let first = login("first-access", &new_label()?, fox.clone()).await?;
    set_name("claude", &first, Some("work"))?;
    let again = login("second-access", &new_label()?, fox).await?;

    assert_eq!(again, first);
    assert_eq!(claude_auth::list_accounts()?.len(), 1);
    assert_eq!(stored(&first)?.access, "second-access");
    assert_eq!(NameBook::load().name("claude", &first), Some("work"));
    Ok(())
}

#[tokio::test]
async fn one_email_in_two_organizations_stays_two_claude_accounts() -> Result<()> {
    let _lock = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _home = EnvVarGuard::set("JCODE_HOME", temp.path());
    let email = "me@example.invalid";

    let personal = login(
        "personal-access",
        &new_label()?,
        profile("acct-1", email, "org-1", "Personal"),
    )
    .await?;
    let team = login(
        "team-access",
        &personal,
        profile("acct-2", email, "org-2", "Acme"),
    )
    .await?;

    assert_ne!(team, personal);
    assert_eq!(stored(&personal)?.access, "personal-access");
    assert_eq!(stored(&team)?.access, "team-access");
    Ok(())
}

#[tokio::test]
async fn a_claude_account_saved_without_identity_is_renewed_only_when_named() -> Result<()> {
    let _lock = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _home = EnvVarGuard::set("JCODE_HOME", temp.path());
    let email = "me@example.invalid";
    let fox = claude_auth::upsert_account(claude_auth::AnthropicAccount {
        label: new_label()?,
        access: "fox-access".into(),
        refresh: "fox-refresh".into(),
        expires: 1,
        email: Some(email.into()),
        subscription_type: Some("max_20x".into()),
        scopes: Vec::new(),
    })?;
    set_org("claude", &fox, Some("Acme"))?;

    let other = login(
        "other-access",
        &new_label()?,
        profile("acct-1", email, "org-2", "Acme"),
    )
    .await?;
    assert_ne!(other, fox);
    assert_eq!(stored(&fox)?.access, "fox-access");

    let renewed = login(
        "renewed-access",
        &fox,
        profile("acct-1", email, "org-1", "Acme"),
    )
    .await?;
    assert_eq!(renewed, fox);
    assert_eq!(stored(&fox)?.access, "renewed-access");
    assert_eq!(
        NameBook::load().identity("claude", &fox),
        Some("acct-1:org-1")
    );

    let third = login(
        "third-access",
        &fox,
        profile("acct-1", email, "org-3", "Acme"),
    )
    .await?;
    assert!(third != fox && third != other);
    assert_eq!(stored(&fox)?.access, "renewed-access");
    Ok(())
}

fn openai_tokens(user: &str, account: &str, access: &str) -> OAuthTokens {
    let claims = serde_json::json!({
        "sub": user,
        "email": "me@example.invalid",
        "https://api.openai.com/auth": {"chatgpt_user_id": user, "chatgpt_account_id": account},
    });
    let id_token = format!(
        "e30.{}.sig",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
    );
    OAuthTokens {
        access_token: access.into(),
        refresh_token: format!("{access}-refresh"),
        expires_at: 2,
        id_token: Some(id_token),
        scopes: Vec::new(),
    }
}

#[test]
fn an_openai_login_already_stored_renews_its_account() -> Result<()> {
    let _lock = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _home = EnvVarGuard::set("JCODE_HOME", temp.path());
    let new_label = || crate::auth::codex::login_target_label(Some("new"));

    let personal = save_openai_tokens_for_account(
        &openai_tokens("user-1", "ws-1", "a1"),
        &new_label()?,
        true,
    )?
    .label;
    let again = save_openai_tokens_for_account(
        &openai_tokens("user-1", "ws-1", "a2"),
        &new_label()?,
        true,
    )?
    .label;
    let team =
        save_openai_tokens_for_account(&openai_tokens("user-1", "ws-2", "a3"), &personal, true)?
            .label;

    assert_eq!(again, personal);
    assert_ne!(team, personal);
    let accounts = crate::auth::codex::list_accounts()?;
    assert_eq!(accounts.len(), 2);
    let access = |label: &str| {
        accounts
            .iter()
            .find(|account| account.label == label)
            .map(|account| account.access_token.clone())
    };
    assert_eq!(access(&personal).as_deref(), Some("a2"));
    assert_eq!(access(&team).as_deref(), Some("a3"));
    Ok(())
}

#[tokio::test]
async fn an_unnamed_claude_login_without_a_profile_never_takes_another_accounts_tokens()
-> Result<()> {
    let _lock = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _home = EnvVarGuard::set("JCODE_HOME", temp.path());
    let email = "me@example.invalid";
    let active = login(
        "active-access",
        &new_label()?,
        profile("acct-1", email, "org-1", "Personal"),
    )
    .await?;
    let other = login(
        "other-access",
        &new_label()?,
        profile("acct-2", email, "org-2", "Acme"),
    )
    .await?;
    claude_auth::set_active_account(&active)?;
    let unnamed = claude_auth::login_target_label(None)?;
    assert_eq!(unnamed, active);

    let saved = login_with("unknown-access", &unnamed, false, 500, "{}").await?;

    assert!(saved.identity_unchecked && saved.unchecked_notice().is_some());
    assert!(saved.label != active && saved.label != other);
    assert_eq!(stored(&active)?.access, "active-access");
    assert_eq!(stored(&saved.label)?.access, "unknown-access");

    let named = login_with("named-access", &other, true, 500, "{}").await?;
    assert_eq!(named.label, other);
    assert!(!named.identity_unchecked);
    assert_eq!(stored(&other)?.access, "named-access");
    Ok(())
}

#[test]
fn an_unnamed_openai_login_without_identity_never_takes_another_accounts_tokens() -> Result<()> {
    let _lock = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _home = EnvVarGuard::set("JCODE_HOME", temp.path());
    let new_label = || crate::auth::codex::login_target_label(Some("new"));
    let first = save_openai_tokens_for_account(
        &openai_tokens("user-1", "ws-1", "a1"),
        &new_label()?,
        true,
    )?
    .label;
    save_openai_tokens_for_account(&openai_tokens("user-2", "ws-2", "a2"), &new_label()?, true)?;
    crate::auth::codex::set_active_account(&first)?;

    let saved = save_openai_tokens_for_account(
        &tokens("opaque-access"),
        &crate::auth::codex::login_target_label(None)?,
        false,
    )?;

    assert!(saved.identity_unchecked);
    assert_ne!(saved.label, first);
    let accounts = crate::auth::codex::list_accounts()?;
    assert_eq!(accounts.len(), 3);
    assert!(
        accounts
            .iter()
            .any(|account| account.label == first && account.access_token == "a1")
    );
    Ok(())
}

#[tokio::test]
async fn a_new_login_is_routed_as_soon_as_discovery_is_forgotten() -> Result<()> {
    let _lock = crate::storage::lock_test_env();
    let temp = tempfile::TempDir::new()?;
    let _home = EnvVarGuard::set("JCODE_HOME", temp.path());
    crate::routing_accounts::forget_discovered();
    let first = login(
        "first-access",
        &new_label()?,
        profile("acct-1", "me@example.invalid", "org-1", "Personal"),
    )
    .await?;
    let routed = |label: &str| {
        let id = format!("claude:{label}");
        crate::routing_accounts::routing()
            .accounts
            .iter()
            .any(|account| account.id == id)
    };
    assert!(routed(&first));

    let second = login(
        "second-access",
        &new_label()?,
        profile("acct-2", "you@example.invalid", "org-2", "Work"),
    )
    .await?;
    crate::routing_accounts::forget_discovered();

    assert!(routed(&second));
    crate::routing_accounts::forget_discovered();
    Ok(())
}
