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

const SELF_HOSTED_BASE: &str = "http://10.99.0.7:8787/v1";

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
                let value = std::env::var(key).ok();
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
        .set_route_selection(&subscription_selection("http://10.99.0.7:8787/v1"))
        .expect_err("no base means nothing to select");
    assert!(
        error.to_string().contains("No Jcode API base is configured"),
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
