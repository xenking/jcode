//! A self-hosted gateway at `JCODE_API_BASE` is the Jcode account runtime.
//!
//! This fork has no hosted default: with no `JCODE_API_BASE` nothing resolves
//! to a public host, and selecting the Jcode route reports "not configured"
//! instead of an identity failure. A configured base is the account runtime
//! even when it serves no models.

use jcode::provider::{MultiProvider, Provider, RouteSelection, RuntimeKey};
use std::sync::{Mutex, MutexGuard};

/// Environment is process-wide, so these tests must not run concurrently.
fn env_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

const SELF_HOSTED_BASE: &str = "http://192.0.2.43:8787/v1";

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn new() -> Self {
        let keys = [
            "JCODE_HOME",
            "JCODE_API_KEY",
            "JCODE_API_BASE",
            "JCODE_SUBSCRIPTION_ACTIVE",
            "JCODE_OPENROUTER_API_BASE",
            "JCODE_OPENROUTER_API_KEY_NAME",
            "JCODE_OPENROUTER_ENV_FILE",
            "JCODE_OPENROUTER_CACHE_NAMESPACE",
            "JCODE_OPENROUTER_PROVIDER_FEATURES",
            "JCODE_OPENROUTER_TRANSPORT_STATE",
            "JCODE_OPENROUTER_ALLOW_NO_AUTH",
            "JCODE_OPENROUTER_PROVIDER",
            "JCODE_OPENROUTER_NO_FALLBACK",
            "OPENROUTER_API_KEY",
        ];
        let saved = keys
            .into_iter()
            .map(|key| {
                let value = jcode_env::var(key).ok();
                jcode::env::remove_var(key);
                (key, value)
            })
            .collect();
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in &self.saved {
            match value {
                Some(value) => jcode::env::set_var(key, value),
                None => jcode::env::remove_var(key),
            }
        }
        jcode::config::invalidate_config_cache();
    }
}

fn subscription_selection(base: &str) -> RouteSelection {
    RouteSelection {
        model: "claude-haiku-5-5".to_string(),
        runtime_key: RuntimeKey::JcodeSubscription,
        api_method: "jcode-subscription".to_string(),
        provider_label: "Jcode Subscription".to_string(),
        detail: base.to_string(),
    }
}

#[test]
fn self_hosted_api_base_keeps_the_subscription_runtime_identity() -> anyhow::Result<()> {
    let _lock = env_lock();
    let _env = EnvGuard::new();
    let temp = tempfile::TempDir::new()?;
    jcode::env::set_var("JCODE_HOME", temp.path());
    jcode::env::set_var("JCODE_API_KEY", "self-hosted-test-key");
    jcode::env::set_var("JCODE_API_BASE", SELF_HOSTED_BASE);
    jcode::config::invalidate_config_cache();

    jcode::cli::startup::register_external_provider_runtimes();

    let providers = MultiProvider::with_preference_fast(true);
    providers
        .set_route_selection(&subscription_selection(SELF_HOSTED_BASE))
        .expect("select the subscription over a self-hosted base");

    assert_eq!(providers.display_name(), "Jcode Subscription");
    assert_eq!(providers.model(), "claude-haiku-5-5");
    Ok(())
}

#[test]
fn no_configured_base_reports_not_configured_and_offers_no_models() -> anyhow::Result<()> {
    let _lock = env_lock();
    let _env = EnvGuard::new();
    let temp = tempfile::TempDir::new()?;
    jcode::env::set_var("JCODE_HOME", temp.path());
    jcode::env::set_var("JCODE_API_KEY", "orphan-key-without-a-base");
    jcode::config::invalidate_config_cache();

    jcode::cli::startup::register_external_provider_runtimes();

    let providers = MultiProvider::with_preference_fast(true);
    let error = providers
        .set_route_selection(&subscription_selection("http://192.0.2.43:8787/v1"))
        .expect_err("no base means nothing to select");
    assert!(
        error
            .to_string()
            .contains("No Jcode API base is configured"),
        "unexpected error: {error}"
    );
    assert!(
        !error.to_string().contains("identity"),
        "must not be an identity failure: {error}"
    );
    Ok(())
}

#[test]
fn unrelated_compatible_endpoint_is_still_not_the_subscription() -> anyhow::Result<()> {
    let _lock = env_lock();
    let _env = EnvGuard::new();
    let temp = tempfile::TempDir::new()?;
    jcode::env::set_var("JCODE_HOME", temp.path());
    jcode::config::invalidate_config_cache();

    jcode::cli::startup::register_external_provider_runtimes();

    // No account base is configured, while the generic OpenAI-compatible slot
    // points elsewhere. It must not answer as the account runtime.
    jcode::env::set_var("JCODE_OPENROUTER_API_BASE", "https://example.com/v1");
    jcode::env::set_var("JCODE_OPENROUTER_API_KEY_NAME", "JCODE_API_KEY");
    jcode::env::set_var("JCODE_API_KEY", "generic-test-key");

    let providers = MultiProvider::with_preference_fast(true);
    let error = providers
        .set_route_selection(&subscription_selection("https://example.com/v1"))
        .expect_err("an unrelated endpoint must not pass as the account runtime");
    assert!(
        error
            .to_string()
            .contains("No Jcode API base is configured"),
        "unexpected error: {error}"
    );
    Ok(())
}

#[tokio::test]
async fn model_list_respects_the_gateway_capability_before_discovery() -> anyhow::Result<()> {
    use std::{net::Ipv4Addr, process::Stdio, sync::Arc, time::Duration};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    for capability in [false, true] {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let base = format!("http://{}/v1", listener.local_addr()?);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server = tokio::spawn({
            let requests = Arc::clone(&requests);
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let path = line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or_default()
                        .to_owned();
                    requests.lock().unwrap().push(path.clone());
                    loop {
                        line.clear();
                        stream.read_line(&mut line).await.unwrap();
                        if line.trim().is_empty() {
                            break;
                        }
                    }
                    let body = match path.as_str() {
                        "/v1/me" => serde_json::json!({
                            "account_id": "fixture", "email": "", "tier": "none", "status": "active",
                            "capabilities": {"models": capability}
                        }),
                        "/v1/models" => serde_json::json!({"data": [{"id": "future-proof-model"}]}),
                        _ => serde_json::json!({}),
                    }
                    .to_string();
                    stream.get_mut().write_all(format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len(),
                    ).as_bytes()).await.unwrap();
                }
            }
        });
        let home = tempfile::TempDir::new()?;
        let output = tokio::time::timeout(
            Duration::from_secs(30),
            tokio::process::Command::new(env!("CARGO_BIN_EXE_jcode"))
                .args(["model", "list", "--provider", "jcode", "--json"])
                .env_clear()
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env("JCODE_HOME", home.path())
                .env("JCODE_TEST_SESSION", "1")
                .env("JCODE_DISABLE_PRICING_REFRESH", "1")
                .env("JCODE_API_BASE", base)
                .env("JCODE_API_KEY", "fixture-key")
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await;
        server.abort();
        let output = output??;
        if capability {
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
            assert_eq!(report["models"], serde_json::json!(["future-proof-model"]));
            assert_eq!(*requests.lock().unwrap(), ["/v1/me", "/v1/models"]);
        } else {
            assert!(
                !output.status.success(),
                "the denied catalog still offered models"
            );
            assert!(
                output.stdout.is_empty(),
                "a denied catalog emitted a model list"
            );
            assert_eq!(*requests.lock().unwrap(), ["/v1/me"]);
        }
    }
    Ok(())
}

#[tokio::test]
async fn usage_json_reports_gateway_models_capability() -> anyhow::Result<()> {
    use std::{net::Ipv4Addr, process::Stdio, time::Duration};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    for models in [Some(false), Some(true), None] {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let base = format!("http://{}/v1", listener.local_addr()?);
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let is_me = line.split_whitespace().nth(1) == Some("/v1/me");
                loop {
                    line.clear();
                    stream.read_line(&mut line).await.unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                }
                let (status, body) = if let (true, Some(models)) = (is_me, models) {
                    ("200 OK", serde_json::json!({
                        "account_id": "fixture", "email": "", "tier": "none", "status": "active",
                        "capabilities": {"models": models}
                    }).to_string())
                } else {
                    ("503 Service Unavailable", "{}".to_string())
                };
                stream.get_mut().write_all(format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
                ).as_bytes()).await.unwrap();
            }
        });
        let home = tempfile::TempDir::new()?;
        let output = tokio::time::timeout(
            Duration::from_secs(30),
            tokio::process::Command::new(env!("CARGO_BIN_EXE_jcode"))
                .args(["usage", "--json"])
                .env_clear()
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env("JCODE_HOME", home.path())
                .env("JCODE_TEST_SESSION", "1")
                .env("JCODE_DISABLE_PRICING_REFRESH", "1")
                .env("JCODE_API_BASE", base)
                .env("JCODE_API_KEY", "fixture-key")
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        server.abort();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        let provider = report["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["provider_name"] == "Jcode Subscription")
            .unwrap();
        assert_eq!(
            provider.get("models").and_then(|value| value.as_bool()),
            models
        );
        assert_eq!(provider["error"].is_null(), models.is_some());
    }
    Ok(())
}
