//! Direct Anthropic Messages API provider runtime (OAuth subscription + API
//! key, SSE streaming, service tiers, reasoning efforts), moved out of
//! `jcode-base` so provider edits compile only this crate plus a binary
//! relink instead of rebuilding the base -> app-core -> tui spine. The
//! binary's composition root registers [`AnthropicProvider`] with
//! `jcode_base::provider::external` at startup.
//!
//! Pure header/attribution helpers that base's usage/sidecar code needs
//! (`apply_oauth_attribution_headers`, `CLAUDE_CLI_USER_AGENT`, API-key
//! loading, cache-TTL toggles) stay in `jcode_base::provider::anthropic`;
//! this crate re-uses them from there.

//! Direct Anthropic API provider
//!
//! Uses the Anthropic Messages API directly without the Python SDK.
//! This provides better control and eliminates the Python dependency.
#![deny(unsafe_code)]

#[cfg(test)]
mod tenant_tests;

mod fast_mode;
mod reasoning_request;
mod service_tiers;
mod usage_recording;

#[cfg(test)]
mod tenant_native_tests;

mod catalog;
#[cfg(test)]
mod egress_tests;
#[cfg(test)]
mod speed_tests;

use jcode_base::auth;
use jcode_base::auth::oauth;
use jcode_provider_core::{
    EventStream, NativeToolResultSender, Provider, SpeedAvailability, SpeedMode, SpeedOption,
};
fn oauth_beta_headers(model: &str) -> &'static str {
    jcode_provider_core::anthropic_oauth_beta_headers(model)
}

use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::StreamExt;
use jcode_base::auth::anthropic::{CLAUDE_CLI_USER_AGENT, load_anthropic_api_key};
use jcode_base::provider::anthropic::{
    AVAILABLE_MODELS, AnthropicCredentialMode, apply_oauth_attribution_headers, is_cache_ttl_1h,
};
#[cfg(test)]
use jcode_base::provider::anthropic::{OAUTH_BETA_HEADERS, effectively_1m};
#[cfg(test)]
use jcode_message_types::{ContentBlock, Role};
use jcode_message_types::{Message, StreamEvent, ToolDefinition};
#[cfg(test)]
use jcode_provider_anthropic::{
    ApiContentBlock, ApiSystem, ToolResultContent, ToolResultContentBlock,
};
use jcode_provider_anthropic::{
    ApiMessage, ApiMetadata, ApiOutputConfig, ApiRequest, ApiThinking, ApiTool,
};
use jcode_provider_core::{
    anthropic_is_1m_model as is_1m_model,
    anthropic_map_tool_name_from_oauth as map_tool_name_from_oauth,
    anthropic_strip_1m_suffix as strip_1m_suffix,
};
use reqwest::Client;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use tokio::sync::{RwLock, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;

/// Anthropic Messages API endpoint
const API_URL: &str = jcode_base::provider::anthropic::ANTHROPIC_MESSAGES_URL;

/// OAuth endpoint (with beta=true query param)
const API_URL_OAUTH: &str = "https://api.anthropic.com/v1/messages?beta=true";

use jcode_base::provider::anthropic::{direct_api_url, direct_auth_mode};

fn configured_direct_headers() -> Result<HeaderMap> {
    let Some(raw) = jcode_env::var("JCODE_ANTHROPIC_HEADERS")
        .ok()
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(HeaderMap::new());
    };
    let headers: std::collections::BTreeMap<String, String> = serde_json::from_str(&raw)
        .context("JCODE_ANTHROPIC_HEADERS must be a JSON object of string values")?;
    let mut result = HeaderMap::new();
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .with_context(|| format!("invalid Anthropic-compatible header name '{name}'"))?;
        let value = HeaderValue::from_str(&value)
            .with_context(|| format!("invalid value for Anthropic-compatible header '{name}'"))?;
        result.insert(name, value);
    }
    Ok(result)
}

#[derive(Clone)]
struct DirectTransportConfig {
    api_url: String,
    #[cfg(test)]
    api_fixture_url: Option<String>,
    oauth_api_url: Option<String>,
    tenant: bool,
    headers: std::result::Result<HeaderMap, String>,
    auth_mode: String,
    auth_header: String,
}

impl DirectTransportConfig {
    fn from_env() -> Self {
        Self {
            api_url: direct_api_url(),
            #[cfg(test)]
            api_fixture_url: None,
            oauth_api_url: None,
            tenant: false,
            headers: configured_direct_headers().map_err(|err| format!("{err:#}")),
            auth_mode: direct_auth_mode(),
            auth_header: jcode_env::var("JCODE_ANTHROPIC_AUTH_HEADER")
                .unwrap_or_else(|_| "x-api-key".to_string()),
        }
    }
}

fn active_anthropic_profile_models() -> Option<Vec<String>> {
    let Ok(profile_name) = jcode_env::var("JCODE_NAMED_PROVIDER_PROFILE") else {
        return None;
    };
    let profile = jcode_base::config::config().providers.get(&profile_name)?;
    if !matches!(
        profile.provider_type,
        jcode_base::config::NamedProviderType::AnthropicCompatible
    ) {
        return None;
    }
    let mut models = profile
        .models
        .iter()
        .map(|configured| configured.id.clone())
        .collect::<Vec<_>>();
    if let Some(default) = &profile.default_model
        && !models.contains(default)
    {
        models.push(default.clone());
    }
    Some(models)
}

#[cfg(test)]
pub(crate) const OAUTH_BETA_HEADERS_1M: &str = jcode_provider_core::ANTHROPIC_OAUTH_BETA_HEADERS_1M;

#[derive(Debug, Clone, Default)]
struct OAuthClientMetadata {
    device_id: Option<String>,
    account_uuid: Option<String>,
    organization_uuid: Option<String>,
    email_address: Option<String>,
}

fn load_official_claude_client_metadata() -> OAuthClientMetadata {
    let path = match jcode_base::storage::user_home_path(".claude.json") {
        Ok(path) => path,
        Err(_) => return OAuthClientMetadata::default(),
    };
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(_) => return OAuthClientMetadata::default(),
    };
    let parsed: Value = match serde_json::from_str(&content) {
        Ok(parsed) => parsed,
        Err(_) => return OAuthClientMetadata::default(),
    };
    let oauth = parsed.get("oauthAccount");
    OAuthClientMetadata {
        device_id: parsed
            .get("userID")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        account_uuid: oauth
            .and_then(|v| v.get("accountUuid"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        organization_uuid: oauth
            .and_then(|v| v.get("organizationUuid"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        email_address: oauth
            .and_then(|v| v.get("emailAddress"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    }
}

fn oauth_request_metadata(session_id: &str) -> ApiMetadata {
    let official = load_official_claude_client_metadata();
    let device_id = official.device_id.unwrap_or_else(|| {
        Uuid::new_v5(&Uuid::NAMESPACE_DNS, session_id.as_bytes())
            .simple()
            .to_string()
    });
    let account_uuid = official
        .account_uuid
        .unwrap_or_else(|| "unknown-account".to_string());
    let user_id = json!({
        "device_id": device_id,
        "account_uuid": account_uuid,
        "session_id": session_id,
    })
    .to_string();
    ApiMetadata { user_id }
}

#[derive(Serialize)]
struct OAuthEvalRequest {
    attributes: OAuthEvalAttributes,
    #[serde(rename = "forcedVariations")]
    forced_variations: std::collections::BTreeMap<String, Value>,
    #[serde(rename = "forcedFeatures")]
    forced_features: Vec<String>,
    url: String,
}

#[derive(Serialize)]
struct OAuthEvalAttributes {
    id: String,
    #[serde(rename = "sessionId")]
    session_id: String,
    #[serde(rename = "deviceID")]
    device_id: String,
    platform: String,
    #[serde(rename = "organizationUUID")]
    organization_uuid: String,
    #[serde(rename = "accountUUID")]
    account_uuid: String,
    #[serde(rename = "userType")]
    user_type: String,
    #[serde(rename = "subscriptionType")]
    subscription_type: String,
    #[serde(rename = "rateLimitTier")]
    rate_limit_tier: String,
    #[serde(rename = "firstTokenTime")]
    first_token_time: i64,
    email: String,
    #[serde(rename = "appVersion")]
    app_version: String,
}

async fn oauth_preflight_get(
    client: &Client,
    headers: &reqwest::header::HeaderMap,
    label: &str,
    url: &str,
) -> Result<()> {
    let resp = client
        .get(url)
        .headers(headers.clone())
        .timeout(std::time::Duration::from_secs(5))
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = jcode_base::util::http_error_body(resp, "HTTP error").await;
        anyhow::bail!("{} returned {}: {}", label, status, body);
    }

    Ok(())
}

async fn oauth_preflight_post_json<T: Serialize + ?Sized>(
    client: &Client,
    headers: &reqwest::header::HeaderMap,
    label: &str,
    url: &str,
    body: &T,
) -> Result<()> {
    let resp = client
        .post(url)
        .headers(headers.clone())
        .timeout(std::time::Duration::from_secs(5))
        .json(body)
        .send()
        .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = jcode_base::util::http_error_body(resp, "HTTP error").await;
        anyhow::bail!("{} returned {}: {}", label, status, body);
    }

    Ok(())
}

fn record_oauth_preflight_result(label: &str, result: Result<()>) -> bool {
    match result {
        Ok(()) => true,
        Err(err) => {
            jcode_base::logging::warn(&format!(
                "Claude OAuth preflight {} failed; continuing because Claude Code treats this bootstrap traffic as nonessential: {:#}",
                label, err
            ));
            false
        }
    }
}

async fn ensure_oauth_preflight(
    client: &Client,
    token: &str,
    session_id: &str,
    done_flag: &AtomicBool,
) -> Result<()> {
    if done_flag.load(Ordering::Relaxed) {
        return Ok(());
    }

    let official = load_official_claude_client_metadata();
    let Some(device_id) = official.device_id else {
        jcode_base::logging::warn(
            "Skipping Claude OAuth preflight: missing userID in ~/.claude.json",
        );
        return Ok(());
    };
    let Some(account_uuid) = official.account_uuid else {
        jcode_base::logging::warn(
            "Skipping Claude OAuth preflight: missing accountUuid in ~/.claude.json",
        );
        return Ok(());
    };
    let Some(organization_uuid) = official.organization_uuid else {
        jcode_base::logging::warn(
            "Skipping Claude OAuth preflight: missing organizationUuid in ~/.claude.json",
        );
        return Ok(());
    };
    let Some(email_address) = official.email_address else {
        jcode_base::logging::warn(
            "Skipping Claude OAuth preflight: missing emailAddress in ~/.claude.json",
        );
        return Ok(());
    };

    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        reqwest::header::HeaderValue::from_str(&format!("Bearer {}", token))?,
    );
    headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static(CLAUDE_CLI_USER_AGENT),
    );
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    headers.insert(
        reqwest::header::HeaderName::from_static("anthropic-beta"),
        reqwest::header::HeaderValue::from_static("oauth-2025-04-20"),
    );

    let eval = OAuthEvalRequest {
        attributes: OAuthEvalAttributes {
            id: device_id.clone(),
            session_id: session_id.to_string(),
            device_id: device_id.clone(),
            platform: std::env::consts::OS.to_string(),
            organization_uuid,
            account_uuid,
            user_type: "external".to_string(),
            subscription_type: jcode_base::auth::claude::get_subscription_type()
                .unwrap_or_else(|| "pro".to_string()),
            rate_limit_tier: "default_claude_ai".to_string(),
            first_token_time: 1_740_976_801_491,
            email: email_address,
            app_version: "2.1.280".to_string(),
        },
        forced_variations: Default::default(),
        forced_features: Vec::new(),
        url: String::new(),
    };

    // These calls are nonessential bootstrap traffic. Run them concurrently so
    // a slow or unreachable endpoint costs at most one per-request timeout
    // instead of stacking four sequential timeouts before the real request.
    let (bootstrap, settings, grove, eval_result) = tokio::join!(
        oauth_preflight_get(
            client,
            &headers,
            "bootstrap",
            "https://api.anthropic.com/api/claude_cli/bootstrap",
        ),
        oauth_preflight_get(
            client,
            &headers,
            "account settings",
            "https://api.anthropic.com/api/oauth/account/settings",
        ),
        oauth_preflight_get(
            client,
            &headers,
            "grove",
            "https://api.anthropic.com/api/claude_code_grove",
        ),
        oauth_preflight_post_json(
            client,
            &headers,
            "eval",
            "https://api.anthropic.com/api/eval/sdk-zAZezfDKGoZuXXKe",
            &eval,
        ),
    );
    let mut all_ok = true;
    all_ok &= record_oauth_preflight_result("bootstrap", bootstrap);
    all_ok &= record_oauth_preflight_result("account settings", settings);
    all_ok &= record_oauth_preflight_result("grove", grove);
    all_ok &= record_oauth_preflight_result("eval", eval_result);

    done_flag.store(true, Ordering::Relaxed);
    if all_ok {
        jcode_base::logging::info("Claude OAuth preflight completed successfully");
    }
    Ok(())
}

/// Quality-first default shared with model routing and first-run selection.
const DEFAULT_MODEL: &str = jcode_provider_core::DEFAULT_CLAUDE_MODEL;

/// API version header
const API_VERSION: &str = "2023-06-01";

/// Maximum number of retries for transient errors
const MAX_RETRIES: u32 = 3;

/// Attempt budget for pure transport faults (connection reset, DNS failure,
/// HTTP/2 stream error). A Wi-Fi roam or DHCP renewal takes several seconds to
/// settle, so the ~3s that [`MAX_RETRIES`] covers can fall entirely inside one
/// blip. Six attempts back off ~1s, 2s, 4s, 8s, 16s (~31s of waiting).
const TRANSPORT_MAX_RETRIES: u32 = 6;

/// Extended transport retries stop once this much time has passed since the
/// first failure, so slow per-attempt timeouts cannot stall a turn for minutes.
const TRANSPORT_RETRY_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

/// Base delay for exponential backoff (in milliseconds)
const RETRY_BASE_DELAY_MS: u64 = 1000;

/// Cached OAuth credentials
#[derive(Clone)]
struct CachedCredentials {
    access_token: String,
    refresh_token: String,
    expires_at: i64,
}

/// Direct Anthropic API provider
pub struct AnthropicProvider {
    tenant: Option<jcode_base::provider::external::TenantNativeProviderSpec>,
    client: Client,
    model: Arc<std::sync::RwLock<String>>,
    reasoning_effort: Arc<std::sync::RwLock<Option<String>>>,
    service_tier: Arc<std::sync::RwLock<Option<String>>>,
    fast: fast_mode::FastState,
    /// Cached OAuth credentials (None if using API key)
    credentials: Arc<RwLock<Option<CachedCredentials>>>,
    credential_mode: Arc<RwLock<AnthropicCredentialMode>>,
    oauth_account: std::sync::RwLock<Option<String>>,
    /// Actual credential resolved for this runtime's latest request: unknown,
    /// OAuth, or API key. Auto may fall back after a failed OAuth refresh.
    request_credential: Arc<AtomicU8>,
    /// Explicit `JCODE_ANTHROPIC_MAX_TOKENS` override. When unset, the output
    /// budget is derived per model so newer generations are not clamped to the
    /// legacy 32K default.
    max_tokens_override: Option<u32>,
    oauth_session_id: String,
    oauth_preflight_done: Arc<AtomicBool>,
    direct_transport: DirectTransportConfig,
    /// Named profiles pin their credential at runtime construction so another
    /// session/profile cannot redirect this runtime to a different process env.
    profile_api_key: Option<std::result::Result<String, String>>,
    profile_models: Option<Vec<String>>,
}

impl AnthropicProvider {
    fn is_usage_exhausted() -> bool {
        let usage = jcode_base::usage::get_sync();
        usage.five_hour >= 0.99 && usage.seven_day >= 0.99
    }

    fn best_available_opus_model(exclude: &str) -> Option<String> {
        let config = jcode_base::config::Config::load().provider;
        let mut models = jcode_base::provider::cached_anthropic_model_ids()
            .unwrap_or_else(jcode_base::provider::known_anthropic_model_ids);
        models.retain(|model| {
            let key = strip_1m_suffix(model).to_ascii_lowercase();
            key.contains("claude-opus")
                && !config.failover_model_excluded(model)
                && strip_1m_suffix(model) != strip_1m_suffix(exclude)
                && !anthropic_model_is_retired(model)
        });
        models.sort_by_key(|model| anthropic_model_quality_rank(model));
        models.into_iter().next()
    }

    fn fallback_for_model_scoped_usage(
        selected_model: &str,
        usage: &jcode_base::usage::UsageData,
    ) -> Option<String> {
        (selected_model.to_ascii_lowercase().contains("fable")
            && usage.model_scoped_exhausted(selected_model))
        .then(|| Self::best_available_opus_model(selected_model))
        .flatten()
    }

    async fn model_after_oauth_quota_check(
        &self,
        token: &str,
        is_oauth: bool,
        selected_model: String,
    ) -> String {
        if self.tenant.is_some()
            || jcode_provider_core::worker_request_is_pinned()
            || !is_oauth
            || self.fast.requested_for(&selected_model)
            || !selected_model.to_ascii_lowercase().contains("fable")
        {
            return selected_model;
        }
        let label = self.oauth_refresh_label();
        let Ok(usage) =
            jcode_base::usage::fetch_usage_for_access_token(token, label.as_deref()).await
        else {
            return selected_model;
        };
        let Some(fallback) = Self::fallback_for_model_scoped_usage(&selected_model, &usage) else {
            return selected_model;
        };
        jcode_base::logging::warn(&format!(
            "Anthropic OAuth model-scoped weekly quota for '{}' is exhausted; routing to '{}'",
            selected_model, fallback
        ));
        *self
            .model
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = fallback.clone();
        fallback
    }

    /// Resolve a usable access token (OAuth or API key) and whether it is OAuth.
    ///
    /// Exposed for the provider-doctor's native Claude driver so it can validate
    /// the credential and fetch the live model catalog through the exact same
    /// resolution path the runtime uses. Returns the bearer token and an
    /// `is_oauth` flag so callers can pick the matching catalog endpoint.
    pub async fn resolve_access_token_for_doctor(&self) -> Result<(String, bool)> {
        self.get_access_token().await
    }

    /// Pin the credential mode (OAuth vs API key) for a provider-doctor run.
    ///
    /// The `claude` login provider is specifically the OAuth/subscription path,
    /// while `claude-api` is the API-key path. The doctor must test the path
    /// implied by the provider id under test, regardless of what
    /// `JCODE_RUNTIME_PROVIDER` happens to be in the current process (e.g. a
    /// self-dev session may have it set to `claude-api`). This also updates
    /// `JCODE_RUNTIME_PROVIDER` so any provider instances the probes build
    /// afterwards inherit the same mode. Errors if the requested credential is
    /// not available, so the doctor can record a clear AUTH failure.
    pub fn pin_credential_mode_for_doctor(&self, oauth: bool) -> Result<()> {
        let mode = if oauth {
            AnthropicCredentialMode::OAuth
        } else {
            AnthropicCredentialMode::ApiKey
        };
        self.set_credential_mode(mode)
    }

    /// Build a native Messages transport without consulting local credentials.
    /// OAuth lifecycle is exclusively owned by the caller's auth proxy.
    pub fn new_tenant(
        spec: jcode_base::provider::external::TenantNativeProviderSpec,
    ) -> Result<Self> {
        spec.validate()?;
        let endpoint = spec.endpoint.clone();
        Ok(Self {
            client: Client::new(),
            model: Arc::new(std::sync::RwLock::new(spec.model.clone())),
            reasoning_effort: Arc::new(std::sync::RwLock::new(None)),
            service_tier: Arc::new(std::sync::RwLock::new(None)),
            fast: fast_mode::FastState::default(),
            credentials: Arc::new(RwLock::new(None)),
            credential_mode: Arc::new(RwLock::new(if spec.oauth {
                AnthropicCredentialMode::OAuth
            } else {
                AnthropicCredentialMode::ApiKey
            })),
            oauth_account: std::sync::RwLock::new(None),
            request_credential: Arc::new(AtomicU8::new(0)),
            max_tokens_override: None,
            oauth_session_id: Uuid::new_v4().to_string(),
            oauth_preflight_done: Arc::new(AtomicBool::new(true)),
            direct_transport: DirectTransportConfig {
                #[cfg(test)]
                api_fixture_url: None,
                api_url: endpoint.clone().unwrap_or_else(|| {
                    if spec.oauth {
                        API_URL_OAUTH.to_owned()
                    } else {
                        API_URL.to_owned()
                    }
                }),
                oauth_api_url: endpoint,
                tenant: true,
                headers: Ok(HeaderMap::new()),
                auth_mode: "header".to_owned(),
                auth_header: "x-api-key".to_owned(),
            },
            profile_api_key: None,
            profile_models: None,
            tenant: Some(spec),
        })
    }

    fn request_metadata(&self) -> ApiMetadata {
        if let Some(spec) = &self.tenant {
            ApiMetadata { user_id: json!({
                "device_id": Uuid::new_v5(&Uuid::NAMESPACE_DNS, self.oauth_session_id.as_bytes()).simple().to_string(),
                "account_uuid": spec.account_id.as_deref().unwrap_or("unknown-account"),
                "session_id": self.oauth_session_id,
            }).to_string() }
        } else {
            oauth_request_metadata(&self.oauth_session_id)
        }
    }

    pub fn new() -> Self {
        let model = jcode_env::var("JCODE_ANTHROPIC_MODEL").unwrap_or_else(|_| {
            if Self::is_usage_exhausted() {
                "claude-sonnet-4-6".to_string()
            } else {
                DEFAULT_MODEL.to_string()
            }
        });

        // Trigger background usage fetch so extra_usage is known before first API call
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async {
                    let _ = jcode_base::usage::get().await;
                });
            }
            Err(error) => {
                jcode_base::logging::debug(&format!("Anthropic usage prewarm deferred: {error}"))
            }
        }

        let max_tokens_override = jcode_env::var("JCODE_ANTHROPIC_MAX_TOKENS")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok());
        let reasoning_effort = jcode_base::config::config()
            .provider
            .anthropic_reasoning_effort
            .as_deref()
            .and_then(Self::normalize_reasoning_effort)
            .map(|effort| Self::store_effort_for_model(&model, &effort));

        let direct_transport = DirectTransportConfig::from_env();
        let profile_api_key = jcode_env::var_os("JCODE_ANTHROPIC_API_BASE")
            .map(|_| load_anthropic_api_key().map_err(|err| format!("{err:#}")));
        let profile_models = active_anthropic_profile_models();

        Self {
            tenant: None,
            client: jcode_provider_core::shared_http_client(),
            model: Arc::new(std::sync::RwLock::new(model)),
            reasoning_effort: Arc::new(std::sync::RwLock::new(reasoning_effort)),
            service_tier: Arc::new(std::sync::RwLock::new(None)),
            fast: fast_mode::FastState::default(),
            oauth_account: std::sync::RwLock::new(None),
            credentials: Arc::new(RwLock::new(None)),
            credential_mode: Arc::new(RwLock::new(AnthropicCredentialMode::from_runtime_env(
                jcode_provider_core::DualAuthProvider::Anthropic,
            ))),
            request_credential: Arc::new(AtomicU8::new(0)),
            max_tokens_override,
            oauth_session_id: Uuid::new_v4().to_string(),
            oauth_preflight_done: Arc::new(AtomicBool::new(false)),
            direct_transport,
            profile_api_key,
            profile_models,
        }
    }

    /// Route OAuth inference to a loopback fixture, without preflight or proxies.
    /// Construct outside a Tokio runtime to avoid background usage prewarming.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_oauth_test_endpoint(mut self, endpoint: &str) -> Result<Self> {
        let url = reqwest::Url::parse(endpoint).context("invalid OAuth fixture URL")?;
        anyhow::ensure!(url.scheme() == "http", "OAuth fixture must use HTTP");
        anyhow::ensure!(
            matches!(url.host_str(), Some("127.0.0.1" | "[::1]")),
            "OAuth fixture must use loopback"
        );
        self.client = Client::builder()
            .no_proxy()
            .build()
            .context("build OAuth fixture client")?;
        self.direct_transport.oauth_api_url = Some(endpoint.to_owned());
        self.oauth_preflight_done.store(true, Ordering::Relaxed);
        *self
            .credential_mode
            .try_write()
            .map_err(|error| anyhow::anyhow!("OAuth fixture credential mode: {error}"))? =
            AnthropicCredentialMode::OAuth;
        Ok(self)
    }

    fn direct_api_key(&self) -> Result<String> {
        if let Some(spec) = &self.tenant {
            anyhow::ensure!(!spec.oauth, "tenant credential is OAuth, not API key");
            return Ok(spec.access_token.clone());
        }
        match &self.profile_api_key {
            Some(Ok(key)) => Ok(key.clone()),
            Some(Err(err)) => anyhow::bail!(err.clone()),
            None => load_anthropic_api_key(),
        }
    }

    fn normalized_model_key(model: &str) -> String {
        strip_1m_suffix(model).trim().to_ascii_lowercase()
    }

    fn model_supports_output_effort(model: &str) -> bool {
        // Shared capability table (with an optimistic default for unknown 5.x+
        // generations); see `jcode_provider_core::anthropic_reasoning_caps`.
        // Fable 5 verified live 2026-07-01; Sonnet 5 verified live 2026-07-07.
        jcode_provider_core::anthropic_reasoning_caps(model).output_effort
    }

    fn model_supports_adaptive_thinking(model: &str) -> bool {
        jcode_provider_core::anthropic_reasoning_caps(model).adaptive_thinking
    }

    fn model_supports_manual_thinking(model: &str) -> bool {
        jcode_provider_core::anthropic_reasoning_caps(model).manual_thinking
    }

    fn model_supports_xhigh_effort(model: &str) -> bool {
        jcode_provider_core::anthropic_reasoning_caps(model).xhigh_effort
    }

    /// `max` effort ("absolute maximum capability with no constraints on token
    /// spending") is a real API level on the `output_config` effort models,
    /// except Claude Opus 4.5 where manual thinking keeps `max` as an alias for
    /// the strongest supported level.
    fn model_supports_max_effort(model: &str) -> bool {
        jcode_provider_core::anthropic_reasoning_caps(model).max_effort
    }

    fn model_supports_reasoning_effort(model: &str) -> bool {
        jcode_provider_core::anthropic_reasoning_caps(model).supports_reasoning_effort()
    }

    fn normalize_reasoning_effort(raw: &str) -> Option<String> {
        let value = raw.trim().to_ascii_lowercase();
        if value.is_empty() || matches!(value.as_str(), "default" | "auto") {
            return None;
        }
        match value.as_str() {
            "off" | "disabled" => Some("none".to_string()),
            // `swarm` is a UI sentinel meaning "configured root effort + use the swarm tool".
            // Stored verbatim; resolved to a real effort in `actual_effort_for_model`.
            "none" | "low" | "medium" | "high" | "xhigh" | "max" | "swarm" => Some(value),
            other => {
                jcode_base::logging::info(&format!(
                    "Warning: Ignoring unsupported Anthropic reasoning effort '{}'; expected none|low|medium|high|xhigh|max.",
                    other
                ));
                None
            }
        }
    }

    fn actual_effort_for_model(model: &str, effort: &str) -> String {
        let effort = jcode_base::prompt::swarm_root_reasoning_effort(effort).unwrap_or(effort);
        Self::resolved_effort_for_model(model, effort)
    }

    fn resolved_effort_for_model(model: &str, effort: &str) -> String {
        if effort == "minimal" {
            "low".to_string()
        } else if effort == "max" && !Self::model_supports_max_effort(model) {
            if Self::model_supports_xhigh_effort(model) {
                "xhigh".to_string()
            } else {
                "high".to_string()
            }
        } else if effort == "xhigh" && !Self::model_supports_xhigh_effort(model) {
            "high".to_string()
        } else {
            effort.to_string()
        }
    }

    /// Like [`Self::actual_effort_for_model`], but preserves the `swarm`
    /// sentinel so the stored/UI value keeps reflecting swarm mode. Used when
    /// persisting the user's choice; request building resolves swarm to a real
    /// effort.
    fn store_effort_for_model(model: &str, effort: &str) -> String {
        if jcode_base::prompt::is_swarm_effort(effort) {
            jcode_base::prompt::SWARM_EFFORT.to_string()
        } else {
            Self::actual_effort_for_model(model, effort)
        }
    }

    /// Default reasoning effort to apply when the user has *not* explicitly
    /// configured one. Claude Opus 5.5 (jcode's default Claude model) defaults
    /// to `medium`. Claude Opus 5 defaults to `low`: it is strong enough
    /// at low effort for day-to-day coding/agentic work, and users can cycle
    /// up when they want deeper reasoning. Older Claude Opus models are
    /// reasoning-heavy flagships, so we default them to `xhigh` where
    /// supported (Opus 4.7/4.8), clamped to `high` on older Opus.
    /// Deliberately NOT `max`: Anthropic recommends `xhigh` as the starting
    /// point for coding/agentic work and reserves `max` for frontier problems
    /// (it costs much more and can overthink). Claude Fable 5 defaults to
    /// `high`: it benefits from deeper reasoning on coding/agentic work.
    /// Every other model keeps the model's own default (no forced effort) so
    /// cheaper models stay cheap.
    fn default_reasoning_effort_for_model(model: &str) -> Option<String> {
        let key = Self::normalized_model_key(model);
        if key.contains("claude-opus-5") {
            Some("low".to_string())
        } else if key.contains("claude-opus") {
            Some(if Self::model_supports_xhigh_effort(model) {
                "xhigh".to_string()
            } else {
                "high".to_string()
            })
        } else if key.contains("claude-fable-5") {
            // Fable 5 defaults to `high` reasoning for stronger day-to-day
            // results. Users can still cycle down for faster/cheaper turns.
            Some("high".to_string())
        } else {
            None
        }
    }

    /// The raw, user-configured reasoning effort for this provider, if any.
    /// `None` means "use the model default" (see
    /// [`Self::default_reasoning_effort_for_model`]).
    fn stored_reasoning_effort(&self) -> Option<String> {
        self.reasoning_effort
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    /// Effective reasoning effort for `model`, resolving the model default when
    /// the user has not configured an explicit effort.
    fn effort_for_model(&self, model: &str) -> Option<String> {
        if !Self::model_supports_reasoning_effort(model) {
            return None;
        }
        Some(
            self.stored_reasoning_effort()
                .or_else(|| Self::default_reasoning_effort_for_model(model))
                .unwrap_or_else(|| "none".to_string()),
        )
    }

    fn model_supports_priority_service_tier(model: &str) -> bool {
        Self::normalized_model_key(model).contains("claude-opus-4-8")
    }

    fn normalize_service_tier(raw: &str) -> Result<Option<String>> {
        let value = raw.trim().to_ascii_lowercase();
        match value.as_str() {
            "" | "default" => Ok(None),
            "off" | "standard" | "standard_only" => Ok(Some("standard_only".to_string())),
            // The Anthropic API uses `auto` for the latency-optimized tier. Keep
            // accepting `priority` because `/fast on` is shared with OpenAI.
            "priority" | "auto" => Ok(Some("auto".to_string())),
            other => anyhow::bail!(
                "Unsupported Anthropic service tier '{}'; expected priority/auto or off/standard_only",
                other
            ),
        }
    }

    fn current_service_tier_for_model(&self, model: &str) -> Option<String> {
        let tier = self
            .service_tier
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
        tier.filter(|_| Self::model_supports_priority_service_tier(model))
    }

    /// Output-token budget for `model`: an explicit env override when set,
    /// otherwise the model's published maximum. A flat default would clamp
    /// 128K-output models to 32K and truncate long agentic turns mid-tool-call.
    fn max_tokens_for(&self, model: &str) -> u32 {
        self.max_tokens_override
            .unwrap_or_else(|| jcode_provider_core::anthropic::anthropic_max_output_tokens(model))
    }

    fn manual_thinking_budget(effort: &str, max_tokens: u32) -> Option<u32> {
        let effort = jcode_base::prompt::swarm_root_reasoning_effort(effort).unwrap_or(effort);
        let desired = match effort {
            "minimal" | "low" => 1_024,
            "medium" => 4_096,
            "high" => 8_192,
            "xhigh" | "max" => 16_384,
            _ => return None,
        };
        let budget = desired.min(max_tokens.saturating_sub(1));
        (budget >= 1_024).then_some(budget)
    }

    fn build_reasoning_request_parts(
        &self,
        model: &str,
        is_oauth: bool,
    ) -> (Option<ApiThinking>, Option<ApiOutputConfig>, Option<f32>) {
        // `display.show_thinking` is a request to *see* the model's reasoning.
        // Anthropic only streams thinking summaries when a thinking request is
        // present, so opting into the display must also opt into generating it.
        let show_thinking =
            self.tenant.is_none() && jcode_base::config::config().display.show_thinking;
        self.build_reasoning_request_parts_inner(model, is_oauth, show_thinking)
    }

    fn build_reasoning_request_parts_inner(
        &self,
        model: &str,
        is_oauth: bool,
        show_thinking: bool,
    ) -> (Option<ApiThinking>, Option<ApiOutputConfig>, Option<f32>) {
        let effort = self
            .stored_reasoning_effort()
            .or_else(|| Self::default_reasoning_effort_for_model(model));
        let resolved = effort.as_deref().map(|effort| {
            jcode_base::prompt::swarm_root_reasoning_effort(effort).unwrap_or(effort)
        });
        self.build_reasoning_request_parts_with_effort(model, is_oauth, show_thinking, resolved)
    }

    fn build_reasoning_request_parts_with_effort(
        &self,
        model: &str,
        is_oauth: bool,
        show_thinking: bool,
        resolved_effort: Option<&str>,
    ) -> (Option<ApiThinking>, Option<ApiOutputConfig>, Option<f32>) {
        Self::build_reasoning_request_parts_for_budget(
            model,
            is_oauth,
            show_thinking,
            resolved_effort,
            self.max_tokens_for(model),
        )
    }

    fn build_reasoning_request_parts_for_budget(
        model: &str,
        is_oauth: bool,
        show_thinking: bool,
        resolved_effort: Option<&str>,
        max_tokens: u32,
    ) -> (Option<ApiThinking>, Option<ApiOutputConfig>, Option<f32>) {
        let always_on = jcode_provider_core::anthropic::anthropic_thinking_always_on(model);
        // On always-on models `none` means the lowest supported effort, never
        // disabled thinking. Keep progress summaries available even at low effort.
        let resolved_effort = match resolved_effort {
            Some("none") if always_on => Some("low"),
            other => other,
        };
        let show_thinking = show_thinking && resolved_effort != Some("none");
        let effort = resolved_effort
            .filter(|effort| *effort != "none" && Self::model_supports_reasoning_effort(model));

        let output_config = effort
            .filter(|_| Self::model_supports_output_effort(model))
            .map(|effort| ApiOutputConfig {
                effort: Self::resolved_effort_for_model(model, effort),
            });

        // When only the display toggle is on (no explicit effort), request
        // thinking without forcing `output_config`, so the model keeps its
        // default reasoning strength and only the thinking *display* is enabled.
        let thinking = if Self::model_supports_adaptive_thinking(model) {
            (always_on || effort.is_some() || show_thinking)
                .then(|| reasoning_request::adaptive_thinking(model))
        } else if Self::model_supports_manual_thinking(model) {
            // Manual-thinking models need a concrete budget. Use the configured
            // effort, or fall back to a minimal budget when only the display
            // toggle is on.
            effort
                .or(show_thinking.then_some("low"))
                .and_then(|effort| Self::manual_thinking_budget(effort, max_tokens))
                .map(|budget_tokens| ApiThinking::Enabled { budget_tokens })
        } else {
            None
        };

        // Extended/adaptive thinking is incompatible with temperature. OAuth path
        // normally mirrors Claude Code's temperature=1.0, so omit it when thinking is active.
        let temperature = if is_oauth && thinking.is_none() {
            Some(1.0)
        } else {
            None
        };

        (thinking, output_config, temperature)
    }

    /// Keep the top-level effort byte-stable across the conversation and replay
    /// each effort change as a mid-conversation control (see
    /// [`jcode_provider_anthropic::effort_controls`]). Only on Anthropic's own
    /// API for models that accept per-message effort, and only with thinking
    /// on: Anthropic rejects a per-message effort with thinking disabled.
    /// Everything else keeps the plain top-level effort.
    fn plan_effort_controls<'a>(
        &self,
        messages: &'a [Message],
        model: &str,
        is_oauth: bool,
        thinking: &Option<ApiThinking>,
        output_config: Option<ApiOutputConfig>,
    ) -> (
        std::borrow::Cow<'a, [Message]>,
        Option<ApiOutputConfig>,
        Option<Value>,
    ) {
        let supported = !jcode_provider_core::worker_request_is_pinned()
            && (is_oauth || self.first_party_api())
            && thinking.is_some()
            && jcode_provider_core::anthropic_per_message_effort(model);
        let plan = supported
            .then(|| {
                jcode_provider_anthropic::effort_controls::plan_effort_controls(
                    messages,
                    strip_1m_suffix(model),
                    output_config.as_ref().map(|config| config.effort.as_str()),
                )
            })
            .flatten();
        let Some(plan) = plan else {
            return (std::borrow::Cow::Borrowed(messages), output_config, None);
        };
        if !plan.inserts.is_empty() {
            jcode_base::logging::info(&format!(
                "Anthropic effort controls: top_level={} effort={} controls={}",
                plan.top_level,
                plan.effort,
                plan.inserts.len()
            ));
        }
        let messages =
            jcode_provider_anthropic::effort_controls::insert_effort_controls(messages, &plan);
        let output_config = Some(ApiOutputConfig {
            effort: plan.top_level,
        });
        (messages, output_config, Some(plan.record))
    }

    /// Get the access token from credentials
    /// Supports both OAuth tokens and direct API keys
    /// Automatically refreshes OAuth tokens when expired
    async fn get_access_token(&self) -> Result<(String, bool)> {
        self.request_credential.store(0, Ordering::Release);
        let result = self.resolve_access_token().await;
        if let Ok((_, is_oauth)) = &result {
            self.request_credential
                .store(if *is_oauth { 1 } else { 2 }, Ordering::Release);
        }
        result
    }

    async fn resolve_access_token(&self) -> Result<(String, bool)> {
        if let Some(spec) = &self.tenant {
            return Ok((spec.access_token.clone(), spec.oauth));
        }
        let mode = *self.credential_mode.read().await;

        // Explicit API-key mode: use the direct API key and surface an error if
        // one is not configured (never silently fall back to OAuth).
        if matches!(mode, AnthropicCredentialMode::ApiKey) {
            let key = self.direct_api_key()?;
            return Ok((key, false)); // false = not OAuth
        }

        // Auto mode prefers OAuth (Claude subscription), but only while those
        // credentials can actually produce a usable access token. A stale
        // jcode OAuth account may still deserialize successfully even after its
        // refresh token has been revoked. Treating that as "OAuth available"
        // prevented the configured API key from ever being tried and made
        // imported Claude Code sessions fail with a 401 on their first turn.
        if matches!(mode, AnthropicCredentialMode::Auto) {
            match self.get_oauth_access_token().await {
                Ok(token) => return Ok(token),
                Err(oauth_err) => match self.direct_api_key() {
                    Ok(key) => {
                        jcode_base::logging::warn(&format!(
                            "Claude OAuth is unusable in automatic credential mode ({oauth_err:#}); falling back to the configured Anthropic API key"
                        ));
                        return Ok((key, false));
                    }
                    Err(_) => return Err(oauth_err),
                },
            }
        }

        self.get_oauth_access_token().await
    }

    fn load_oauth_credentials(&self) -> Result<auth::claude::ClaudeCredentials> {
        match self.oauth_account_label() {
            Some(label) => auth::claude::load_credentials_for_account(&label),
            None => auth::claude::load_credentials(),
        }
    }

    /// The egress transport of the credential serving this request. OAuth is
    /// keyed by account label, an API key by the bare `claude` provider entry.
    async fn egress_transport(&self, is_oauth: bool) -> Result<jcode_base::egress::Transport> {
        if self.tenant.is_some() {
            return Ok(jcode_base::egress::Transport::default());
        }
        let label = if is_oauth {
            self.oauth_refresh_label()
        } else {
            None
        };
        jcode_base::egress::transport("claude", label.as_deref()).await
    }

    fn oauth_refresh_label(&self) -> Option<String> {
        if self.tenant.is_some() {
            return None;
        }
        self.oauth_account_label()
            .or_else(auth::claude::active_account_label)
    }

    fn catalog_scope_for_route(&self, oauth: bool) -> String {
        if self.tenant.is_some() {
            return format!("tenant-session::{}", self.oauth_session_id);
        }
        if oauth && let Some(label) = self.oauth_account_label() {
            format!("oauth::{label}")
        } else {
            jcode_base::provider::anthropic_catalog_scope_for_route(oauth)
        }
    }

    async fn get_oauth_access_token(&self) -> Result<(String, bool)> {
        if let Some(spec) = &self.tenant {
            anyhow::ensure!(spec.oauth, "tenant credential is API key, not OAuth");
            return Ok((spec.access_token.clone(), true));
        }
        // The cache is a snapshot for retrying an in-flight turn, not the
        // authority for a new turn. Login/import and refresh update the store.
        let fresh_creds = self
            .load_oauth_credentials()
            .context("Failed to load Claude credentials")?;

        if !fresh_creds.scopes.is_empty()
            && !oauth::claude_scopes_have_inference(&fresh_creds.scopes)
        {
            anyhow::bail!(
                "Claude OAuth credentials are missing the required user:inference scope (scopes: {}). Run `jcode login --provider claude` to mint a fresh Claude.ai OAuth token, or import/use a fresh Claude Code login.",
                fresh_creds.scopes.join(" ")
            );
        }

        let now = chrono::Utc::now().timestamp_millis();
        if fresh_creds.expires_at >= now + 300_000
            && self
                .credentials
                .read()
                .await
                .as_ref()
                .is_some_and(|cached| {
                    cached.access_token == fresh_creds.access_token
                        && cached.refresh_token == fresh_creds.refresh_token
                        && cached.expires_at == fresh_creds.expires_at
                })
        {
            return Ok((fresh_creds.access_token, true));
        }

        // Check if token needs refresh (expired or expiring within 5 minutes)
        if fresh_creds.expires_at < now + 300_000 && !fresh_creds.refresh_token.is_empty() {
            let active_label = self.oauth_refresh_label();
            let refreshed = match active_label.as_deref() {
                Some(label) => {
                    oauth::refresh_claude_tokens_for_account(&fresh_creds.refresh_token, label)
                        .await
                }
                None => oauth::refresh_claude_tokens(&fresh_creds.refresh_token).await,
            };
            match refreshed {
                Ok(refreshed) => {
                    // Cache the refreshed credentials
                    let mut cached = self.credentials.write().await;
                    *cached = Some(CachedCredentials {
                        access_token: refreshed.access_token.clone(),
                        refresh_token: refreshed.refresh_token,
                        expires_at: refreshed.expires_at,
                    });

                    return Ok((refreshed.access_token, true));
                }
                Err(e) => {
                    // A still-unexpired token may remain usable until its
                    // actual expiry even when a proactive refresh fails. Once
                    // expired, however, returning it only guarantees a 401 and
                    // prevents Auto mode from trying its API-key fallback.
                    if fresh_creds.expires_at <= chrono::Utc::now().timestamp_millis() {
                        anyhow::bail!("Claude OAuth token is expired and refresh failed: {e:#}");
                    }
                }
            }
        }

        if fresh_creds.expires_at <= now {
            anyhow::bail!(
                "Claude OAuth token is expired and no usable refresh token is available. Run `jcode login --provider claude` to refresh OAuth credentials"
            );
        }

        // Cache and return the still-usable loaded credentials.
        let mut cached = self.credentials.write().await;
        *cached = Some(CachedCredentials {
            access_token: fresh_creds.access_token.clone(),
            refresh_token: fresh_creds.refresh_token,
            expires_at: fresh_creds.expires_at,
        });

        Ok((fresh_creds.access_token, true))
    }

    pub(crate) fn set_credential_mode(&self, mode: AnthropicCredentialMode) -> Result<()> {
        anyhow::ensure!(self.tenant.is_none(), "tenant credential mode is immutable");
        match mode {
            AnthropicCredentialMode::Auto => {}
            AnthropicCredentialMode::ApiKey => {
                load_anthropic_api_key()?;
            }
            AnthropicCredentialMode::OAuth => {
                self.load_oauth_credentials()
                    .context("Failed to load Claude credentials")?;
            }
        }
        let mut mode_guard = self.credential_mode.try_write().map_err(|_| {
            anyhow::anyhow!(
                "Cannot change Anthropic credential mode while a request is in progress"
            )
        })?;
        if *mode_guard != mode {
            self.fast.select(None);
        }
        *mode_guard = mode;
        self.request_credential.store(0, Ordering::Release);
        drop(mode_guard);
        if let Ok(mut cached) = self.credentials.try_write() {
            *cached = None;
        }
        // Keep the runtime provider identity in sync with the explicit credential
        // choice so UI surfaces (model picker, header widget) report the auth
        // method that requests will actually use, instead of inferring it from
        // credential presence. `Auto` leaves the existing identity untouched.
        if let Some(route) = mode.auth_route(jcode_provider_core::DualAuthProvider::Anthropic) {
            jcode_base::env::set_var("JCODE_RUNTIME_PROVIDER", route.runtime_provider_key());
        }
        // Drop any cached auth snapshot so surfaces that still consult the cheap
        // cached probe (auto-mode resolution, usage availability, account labels)
        // re-derive from the new credential choice on their next read instead of
        // lingering on a snapshot taken before the switch.
        jcode_base::auth::AuthStatus::invalidate_cached_status();
        Ok(())
    }

    pub(crate) fn credential_mode_snapshot(&self) -> AnthropicCredentialMode {
        self.credential_mode
            .try_read()
            .map(|mode| *mode)
            .unwrap_or(AnthropicCredentialMode::Auto)
    }

    /// Convert our Message type to Anthropic API format
    /// Also repairs dangling tool_uses by injecting synthetic tool_results
    #[cfg(test)]
    fn format_messages(
        &self,
        messages: &[Message],
        is_oauth: bool,
        api_tools: &[ApiTool],
    ) -> Vec<ApiMessage> {
        jcode_provider_anthropic::format_messages_with_tools(messages, is_oauth, api_tools)
    }

    /// Format messages, replaying stored server tool blocks verbatim when the
    /// matching server tool is attached to this request (`native_replay`).
    fn format_messages_native(
        &self,
        messages: &[Message],
        is_oauth: bool,
        api_tools: &[ApiTool],
        native_replay: bool,
    ) -> Vec<ApiMessage> {
        jcode_provider_anthropic::format_messages_with_native(
            messages,
            is_oauth,
            api_tools,
            native_replay,
        )
    }

    fn server_tools_for_request(&self, first_party: bool, tools: &[ToolDefinition]) -> Vec<Value> {
        if self.tenant.is_some() {
            if !native_web_search::session_offers_websearch(tools) {
                return Vec::new();
            }
            native_web_search::server_tools_with_config(
                &jcode_base::config::WebSearchConfig::default(),
                first_party,
            )
        } else {
            native_web_search::server_tools_for_request(first_party, tools)
        }
    }
    /// True when requests go to Anthropic's own Messages API rather than a
    /// custom gateway, which may not implement server tools.
    fn first_party_api(&self) -> bool {
        self.tenant.is_some() || self.direct_transport.api_url == API_URL
    }

    fn first_party_fast_api(&self) -> bool {
        self.first_party_api()
            && self.direct_transport.auth_mode == "header"
            && self
                .direct_transport
                .auth_header
                .eq_ignore_ascii_case("x-api-key")
    }

    fn fast_credential(&self) -> Option<fast_mode::Credential> {
        use fast_mode::Credential;
        use jcode_provider_core::ResolvedCredential;
        match self.active_resolved_credential().or_else(|| {
            if self.load_oauth_credentials().is_ok() {
                Some(ResolvedCredential::Oauth)
            } else if self.direct_api_key().is_ok() {
                Some(ResolvedCredential::ApiKey)
            } else {
                None
            }
        })? {
            ResolvedCredential::Oauth => Some(Credential::OAuth(
                self.oauth_refresh_label()
                    .unwrap_or_else(|| "default".into()),
            )),
            ResolvedCredential::ApiKey if self.first_party_fast_api() => Some(Credential::ApiKey(
                Self::fast_api_identity(&self.direct_api_key().ok()?),
            )),
            _ => None,
        }
    }

    fn fast_target(&self, model: &str) -> Option<fast_mode::Target> {
        fast_mode::capability(model, false)?;
        let credential = self.fast_credential()?;
        fast_mode::capability(model, matches!(credential, fast_mode::Credential::OAuth(_)))?;
        Some(fast_mode::Target {
            model: model.to_string(),
            credential,
        })
    }

    fn fast_api_identity(token: &str) -> String {
        jcode_base::provider::openai_catalog_scope_for_credential(false, token)
    }

    fn fast_request(
        &self,
        model: &str,
        token: &str,
        is_oauth: bool,
    ) -> Result<Option<fast_mode::Request>> {
        if !self.fast.requested_for(model) {
            return Ok(None);
        }
        anyhow::ensure!(
            is_oauth || self.first_party_fast_api(),
            "Anthropic Fast requires the selected native credential route"
        );
        let credential = if is_oauth {
            fast_mode::Credential::OAuth(
                usage_recording::credential_label(true, token)
                    .context("Cannot identify the selected Anthropic Fast account")?,
            )
        } else {
            fast_mode::Credential::ApiKey(Self::fast_api_identity(token))
        };
        let target = fast_mode::Target {
            model: model.to_string(),
            credential,
        };
        let wire = fast_mode::capability(model, is_oauth)
            .context("The selected model no longer supports Anthropic Fast")?;
        self.fast.request(target, wire).map(Some).context("The Anthropic credential route changed after selecting Fast; choose a speed before retrying")
    }

    /// Convert our ContentBlock to Anthropic API format
    #[cfg(test)]
    fn format_content_blocks(
        &self,
        blocks: &[ContentBlock],
        is_oauth: bool,
    ) -> Vec<ApiContentBlock> {
        jcode_provider_anthropic::format_content_blocks(blocks, is_oauth)
    }
}

impl Default for AnthropicProvider {
    fn default() -> Self {
        Self::new()
    }
}

fn log_anthropic_canonical_input(
    model: &str,
    format: &str,
    request: &ApiRequest,
    is_oauth: bool,
    split_prompt: bool,
    cache_boundary: (usize, usize),
) {
    let payload = match anthropic_canonical_payload(request) {
        Ok(payload) => payload,
        Err(error) => {
            jcode_base::logging::warn(&format!(
                "Anthropic canonical diagnostic serialization failed: {error}"
            ));
            return;
        }
    };
    let message_items = payload["messages"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let system_value = payload.get("system").filter(|value| !value.is_null());
    let tools_value = payload.get("tools").filter(|value| !value.is_null());

    jcode_provider_core::fingerprint::log_provider_canonical_input(
        "anthropic",
        model,
        format,
        &payload,
        message_items,
        system_value,
        tools_value,
        request.tools.as_ref().map(|tools| tools.len()),
        &[
            ("oauth", is_oauth.to_string()),
            ("split_prompt", split_prompt.to_string()),
        ],
    );
    jcode_provider_core::fingerprint::note_anthropic_cache_boundary(
        message_items,
        cache_boundary,
        tools_value,
    );
}

fn anthropic_canonical_payload(request: &ApiRequest) -> serde_json::Result<Value> {
    let messages_value = serde_json::to_value(&request.messages)?;
    let system_value = serde_json::to_value(&request.system)?;
    let tools_value = serde_json::to_value(&request.tools)?;
    let mut payload = serde_json::Map::from_iter([
        ("model".into(), json!(&request.model)),
        ("max_tokens".into(), json!(request.max_tokens)),
        ("thinking".into(), json!(&request.thinking)),
        ("output_config".into(), json!(&request.output_config)),
        ("temperature".into(), json!(request.temperature)),
        ("messages".into(), messages_value),
        ("system".into(), system_value),
        ("tools".into(), tools_value),
    ]);
    if let Some(speed) = request.speed {
        payload.insert("speed".into(), json!(speed));
    }
    Ok(Value::Object(payload))
}

#[cfg(test)]
mod canonical_input_tests {
    use super::*;

    #[test]
    fn canonical_payload_preserves_schema_hash_and_nulls() {
        for present in [false, true] {
            let request = ApiRequest {
                model: "fixture-model".into(),
                max_tokens: 100,
                system: present.then(|| jcode_provider_anthropic::ApiSystem::Blocks(vec![])),
                messages: vec![ApiMessage {
                    role: "user".into(),
                    content: vec![ApiContentBlock::Text {
                        text: "hello 雪".into(),
                        cache_control: None,
                    }],
                }],
                tools: present.then(Vec::new),
                tool_choice: None,
                metadata: None,
                thinking: None,
                output_config: None,
                temperature: Some(0.5),
                service_tier: None,
                speed: None,
                stream: true,
                effort_record: None,
            };
            let messages = serde_json::to_value(&request.messages).unwrap();
            let system = request
                .system
                .as_ref()
                .map(|v| serde_json::to_value(v).unwrap());
            let tools = request
                .tools
                .as_ref()
                .map(|v| serde_json::to_value(v).unwrap());
            let legacy = json!({"model": request.model, "max_tokens": request.max_tokens,
                "system": system, "messages": messages, "tools": tools,
                "thinking": request.thinking, "output_config": request.output_config,
                "temperature": request.temperature});
            let payload = anthropic_canonical_payload(&request).unwrap();
            assert_eq!(payload, legacy);
            assert_eq!(
                serde_json::to_vec(&payload).unwrap(),
                serde_json::to_vec(&legacy).unwrap()
            );
            assert_eq!(
                jcode_provider_core::fingerprint::stable_hash_json(&payload),
                jcode_provider_core::fingerprint::stable_hash_json(&legacy)
            );
            assert_eq!(payload["messages"].as_array().unwrap().len(), 1);
            assert_eq!(payload["system"].is_null(), !present);
            assert_eq!(payload["tools"].is_null(), !present);
            assert_eq!(request.tools.as_ref().map(Vec::len), present.then_some(0));
            assert_eq!(payload.as_object().unwrap().len(), 8);
        }
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn api_key_long_context_pricing(
        &self,
    ) -> jcode_provider_core::context_pricing::LongContextPricing {
        use jcode_provider_core::{RuntimeKey, context_pricing};
        context_pricing::long_context_pricing(
            &RuntimeKey::AnthropicApiKey,
            &self.model(),
            self.direct_transport.api_url.strip_suffix("/messages"),
        )
    }

    async fn complete(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        system: &str,
        _resume_session_id: Option<&str>,
    ) -> Result<EventStream> {
        let (token, is_oauth) = self.get_access_token().await?;
        // Fails closed when the credential's required egress proxy is down.
        let transport = self.egress_transport(is_oauth).await?;
        let client = transport.client_or(&self.client);
        if is_oauth && self.tenant.is_none() {
            ensure_oauth_preflight(
                &client,
                &token,
                &self.oauth_session_id,
                &self.oauth_preflight_done,
            )
            .await?;
        }
        let selected_model = self
            .model
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let model = self
            .model_after_oauth_quota_check(&token, is_oauth, selected_model)
            .await;
        let fast = self.fast_request(&model, &token, is_oauth)?;
        let api_model = strip_1m_suffix(&model).to_string();

        // Format request
        let server_tools = self.server_tools_for_request(
            // OAuth always targets api.anthropic.com, regardless of a gateway
            // base URL configured for API-key use.
            is_oauth || self.first_party_api(),
            tools,
        );
        let tools = native_web_search::without_local_websearch(tools, &server_tools);
        let cache_ttl_1h = is_cache_ttl_1h();
        let api_tools = jcode_provider_anthropic::format_tools(&tools, is_oauth, cache_ttl_1h);
        let (thinking, output_config, temperature) =
            self.build_reasoning_request_parts(&model, is_oauth);
        let (messages, output_config, effort_record) =
            self.plan_effort_controls(messages, &model, is_oauth, &thinking, output_config);
        let (api_messages, cache_boundary) =
            jcode_provider_anthropic::format_messages_for_request_with_boundary(
                &messages,
                is_oauth,
                &api_tools,
                !server_tools.is_empty(),
                "",
                cache_ttl_1h,
            );

        let request = ApiRequest {
            model: api_model,
            max_tokens: self.max_tokens_for(&model),
            system: jcode_provider_anthropic::build_system_param(system, is_oauth, cache_ttl_1h),
            messages: api_messages,
            tools: jcode_provider_anthropic::request_tools(api_tools, server_tools),
            tool_choice: jcode_provider_core::tools_forbidden()
                .then_some(jcode_provider_anthropic::ApiToolChoice::None),
            metadata: if is_oauth {
                Some(self.request_metadata())
            } else {
                None
            },
            thinking,
            output_config,
            temperature,
            service_tier: self.current_service_tier_for_model(&model),
            speed: fast
                .as_ref()
                .and_then(fast_mode::Request::mode)
                .map(|_| "fast"),
            stream: true,
            effort_record,
        };

        log_anthropic_canonical_input(
            &model,
            "anthropic_messages",
            &request,
            is_oauth,
            false,
            cache_boundary,
        );

        jcode_base::logging::info(&format!(
            "Anthropic transport: HTTPS SSE stream (oauth={})",
            is_oauth
        ));

        // Create channel for streaming events
        let (tx, rx) = mpsc::channel::<Result<StreamEvent>>(100);

        // Clone what we need for the async task
        let credentials = Arc::clone(&self.credentials);
        let oauth_account_label = self.oauth_refresh_label();
        let oauth_session_id = self.oauth_session_id.clone();
        let model_state = Arc::clone(&self.model);
        let direct_transport = self.direct_transport.clone();
        let retry_settings = reasoning_request::RetrySettings::from_provider(self);

        // Spawn task to handle streaming with retry logic.
        // This includes forced OAuth refresh on auth failures.
        let cache_capture = jcode_provider_core::cache_keepalive::Capture::current();
        let stream_task = async move {
            if tx
                .send(Ok(StreamEvent::ConnectionType {
                    connection: "https/sse".to_string(),
                }))
                .await
                .is_err()
            {
                return;
            }
            run_stream_with_retries(
                client,
                transport,
                token,
                is_oauth,
                request,
                tx,
                credentials,
                oauth_account_label,
                model,
                oauth_session_id,
                model_state,
                direct_transport,
                retry_settings,
                fast,
            )
            .await;
        };
        tokio::spawn(jcode_provider_core::cache_keepalive::Capture::scope(
            cache_capture,
            jcode_provider_core::RequestScope::capture().run(stream_task),
        ));

        Ok(Box::pin(ReceiverStream::new(rx)))
    }

    fn model(&self) -> String {
        self.model
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn credential_mode(&self) -> jcode_provider_core::CredentialMode {
        self.credential_mode_snapshot()
    }

    fn active_resolved_credential(&self) -> Option<jcode_provider_core::ResolvedCredential> {
        use jcode_provider_core::ResolvedCredential;
        match self.credential_mode_snapshot() {
            AnthropicCredentialMode::OAuth => Some(ResolvedCredential::Oauth),
            AnthropicCredentialMode::ApiKey => Some(ResolvedCredential::ApiKey),
            AnthropicCredentialMode::Auto => {
                match self.request_credential.load(Ordering::Acquire) {
                    1 => Some(ResolvedCredential::Oauth),
                    2 => Some(ResolvedCredential::ApiKey),
                    _ => None,
                }
            }
        }
    }

    fn set_oauth_account(&self, label: Option<&str>) -> Result<()> {
        anyhow::ensure!(self.tenant.is_none(), "tenant account is vault-managed");
        if let Some(label) = label {
            auth::claude::load_credentials_for_account(label)?;
        }
        let mut cached = self.credentials.try_write().map_err(|_| {
            anyhow::anyhow!("Cannot change Claude account while credentials are in use")
        })?;
        if self.oauth_account_label().as_deref() != label {
            self.fast.select(None);
        }
        *self
            .oauth_account
            .write()
            .unwrap_or_else(|p| p.into_inner()) = label.map(str::to_owned);
        *cached = None;
        self.request_credential.store(0, Ordering::Release);
        self.oauth_preflight_done.store(false, Ordering::Release);
        Ok(())
    }

    fn oauth_account_label(&self) -> Option<String> {
        self.oauth_account
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn active_oauth_account_email(&self) -> Option<String> {
        if self.tenant.is_some() {
            return None;
        }
        if self.active_resolved_credential() != Some(jcode_provider_core::ResolvedCredential::Oauth)
        {
            return None;
        }
        let cached = match self.credentials.try_read() {
            Ok(cached) => cached,
            Err(error) => {
                jcode_base::logging::debug(&format!(
                    "Anthropic account identity deferred while credentials are in use: {error}"
                ));
                return None;
            }
        };
        let accounts = match auth::claude::list_accounts() {
            Ok(accounts) => accounts,
            Err(error) => {
                jcode_base::logging::warn(&format!(
                    "Cannot read Anthropic OAuth account identities: {error:#}"
                ));
                return None;
            }
        };
        let Some(cached) = cached.as_ref() else {
            // Binding an account clears the token cache until the next request.
            // The explicit binding still names the exact account that will
            // serve, so a just-switched route can show its identity at once.
            // An unbound runtime stays unknown: never guess the global account.
            let label = self.oauth_account_label()?;
            return accounts
                .into_iter()
                .find(|account| account.label == label)
                .and_then(|account| account.email);
        };
        accounts.into_iter().find_map(|account| {
            let matches = (!cached.access_token.is_empty()
                && account.access == cached.access_token)
                || (!cached.refresh_token.is_empty() && account.refresh == cached.refresh_token);
            matches.then_some(account.email).flatten()
        })
    }

    fn set_credential_mode(&self, mode: jcode_provider_core::CredentialMode) -> Result<()> {
        AnthropicProvider::set_credential_mode(self, mode)
    }

    fn set_model(&self, model: &str) -> Result<()> {
        // Native-1M models (Opus 4.8/4.7) no longer carry a redundant `[1m]`
        // alias. Gracefully migrate a stale `<model>[1m]` id (from old config or
        // a restored session) to its canonical form, since the suffix is a no-op
        // for these models.
        let model: &str = if is_1m_model(model)
            && matches!(
                jcode_provider_core::anthropic_context_mode(model),
                jcode_provider_core::AnthropicContextMode::Native1M
            ) {
            strip_1m_suffix(model)
        } else {
            model
        };
        if self.tenant.is_none()
            && !self
                .profile_models
                .as_ref()
                .is_some_and(|models| models.iter().any(|configured| configured == model))
            && !jcode_base::provider::known_anthropic_model_ids()
                .iter()
                .any(|known| known == model)
        {
            anyhow::bail!("Model {} not supported by Anthropic provider", model);
        }
        if self.model() != model {
            self.fast.select(None);
        }
        *self
            .model
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = model.to_string();
        match self.reasoning_effort.write() {
            Ok(mut guard) => {
                if let Some(current) = guard.clone() {
                    *guard = Some(Self::store_effort_for_model(model, &current));
                }
            }
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                if let Some(current) = guard.clone() {
                    *guard = Some(Self::store_effort_for_model(model, &current));
                }
            }
        }
        Ok(())
    }

    fn available_models(&self) -> Vec<&'static str> {
        AVAILABLE_MODELS.to_vec()
    }

    fn available_models_for_switching(&self) -> Vec<String> {
        if self.tenant.is_some() {
            return vec![self.model()];
        }
        // Include both routes for model resolution. The picker reads each
        // route's scoped snapshot and never copies these IDs across routes.
        jcode_base::provider::known_anthropic_model_ids()
    }

    fn available_models_display(&self) -> Vec<String> {
        self.available_models_for_switching()
    }

    fn reasoning_effort(&self) -> Option<String> {
        let model = self.model();
        if !Self::model_supports_reasoning_effort(&model) {
            return None;
        }
        // Surface the *effective* effort so the UI/status reflects the Opus
        // default (e.g. `xhigh`) when the user has not picked one explicitly.
        self.effort_for_model(&model)
    }

    fn set_reasoning_effort(&self, effort: &str) -> Result<()> {
        let requested = effort.trim().to_ascii_lowercase();
        if !requested.is_empty()
            && !matches!(
                requested.as_str(),
                "default"
                    | "auto"
                    | "off"
                    | "disabled"
                    | "none"
                    | "low"
                    | "medium"
                    | "high"
                    | "xhigh"
                    | "max"
                    | "swarm"
            )
        {
            anyhow::bail!(
                "Unsupported Anthropic reasoning effort '{}'; expected none|low|medium|high|xhigh|max|swarm",
                effort
            );
        }
        let normalized = Self::normalize_reasoning_effort(effort);
        let model = self.model();
        if normalized.is_some() && !Self::model_supports_reasoning_effort(&model) {
            anyhow::bail!(
                "Reasoning effort is only supported for Claude 3.7 reasoning models and Claude 4.5+ models that expose Anthropic thinking/output_config"
            );
        }
        if normalized.as_deref() == Some("xhigh") && !Self::model_supports_xhigh_effort(&model) {
            anyhow::bail!(
                "Anthropic xhigh effort is not supported by this model (available on Opus 4.7+, Sonnet 5+, and Fable 5+)"
            );
        }
        let normalized = normalized.map(|effort| Self::store_effort_for_model(&model, &effort));
        match self.reasoning_effort.write() {
            Ok(mut guard) => {
                *guard = normalized;
                Ok(())
            }
            Err(poisoned) => {
                *poisoned.into_inner() = normalized;
                Ok(())
            }
        }
    }

    fn available_efforts(&self) -> Vec<&'static str> {
        let model = self.model();
        if !Self::model_supports_reasoning_effort(&model) {
            return vec![];
        }
        let mut efforts = vec!["none", "low", "medium", "high"];
        if Self::model_supports_xhigh_effort(&model) {
            efforts.push("xhigh");
        }
        if Self::model_supports_max_effort(&model) {
            efforts.push("max");
        }
        efforts.push("swarm");
        efforts
    }

    fn speed_options(&self, model: &str) -> Vec<SpeedOption> {
        let mut options = vec![SpeedOption::standard()];
        let Some(target) = self.fast_target(model) else {
            return options;
        };
        let (block, served) = self.fast.status(&target);
        let availability = if block.is_some() {
            SpeedAvailability::Unavailable
        } else if served == Some(fast_mode::ServedSpeed::Fast) {
            SpeedAvailability::Available
        } else {
            SpeedAvailability::Unknown
        };
        options.push(SpeedOption {
            mode: SpeedMode::Fast,
            availability,
            reason: Some(match block {
                Some(block) => block.detail(),
                None => fast_mode::pricing_notice(&target),
            }),
        });
        options
    }

    fn speed_mode(&self) -> SpeedMode {
        match self.fast_target(&self.model()) {
            Some(target) if self.fast.selected(&target) => SpeedMode::Fast,
            _ => SpeedMode::Standard,
        }
    }

    fn speed_route_identity(&self) -> Option<String> {
        match self.fast_credential()? {
            fast_mode::Credential::ApiKey(fingerprint) => Some(format!("anthropic:{fingerprint}")),
            fast_mode::Credential::OAuth(label) => Some(format!("anthropic:oauth:{label}")),
        }
    }

    fn set_speed_mode(&self, mode: SpeedMode) -> Result<()> {
        let target = match mode {
            SpeedMode::Standard => None,
            SpeedMode::Fast => Some(self.fast_target(&self.model()).context(
                "Anthropic Fast is not supported on the current model and credential route",
            )?),
            SpeedMode::Ultrafast => anyhow::bail!("Anthropic does not offer Ultrafast speed"),
        };
        self.fast.select(target);
        Ok(())
    }

    fn service_tier(&self) -> Option<String> {
        self.selected_service_tier()
    }

    fn set_service_tier(&self, service_tier: &str) -> Result<()> {
        self.select_service_tier(service_tier)
    }

    fn available_service_tiers(&self) -> Vec<&'static str> {
        self.selectable_service_tiers()
    }

    async fn prefetch_models(&self) -> Result<()> {
        self.refresh_catalogs(false).await
    }

    async fn refresh_model_catalog(
        &self,
    ) -> Result<jcode_provider_core::ModelCatalogRefreshSummary> {
        let before_models = self.available_models_display();
        let before_routes = self.model_routes();
        self.refresh_catalogs(true).await?;
        Ok(jcode_provider_core::summarize_model_catalog_refresh(
            before_models,
            self.available_models_display(),
            before_routes,
            self.model_routes(),
        ))
    }

    fn supports_tool_choice_none(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "anthropic"
    }

    fn context_window(&self) -> usize {
        if self.tenant.is_some() {
            return jcode_provider_core::context_limit_for_model_with_provider(
                &self.model(),
                Some("claude"),
            )
            .unwrap_or(jcode_provider_core::DEFAULT_CONTEXT_LIMIT);
        }
        context_window::resolve(&self.model())
    }

    fn supports_image_input(&self) -> bool {
        true
    }

    fn supports_deferred_tools(&self) -> bool {
        // Deferred loading and `tool_reference` are first-party Messages API
        // features. Custom gateways (JCODE_ANTHROPIC_API_URL) may proxy a
        // different backend that rejects the fields, so keep them eager there.
        self.tenant.is_some() || self.direct_transport.api_url == API_URL
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(Self {
            tenant: self.tenant.clone(),
            client: self.client.clone(),
            model: Arc::new(std::sync::RwLock::new(
                self.model
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone(),
            )),
            reasoning_effort: Arc::new(std::sync::RwLock::new(self.stored_reasoning_effort())),
            service_tier: Arc::new(std::sync::RwLock::new(self.service_tier())),
            fast: self.fast.fork(),
            credentials: Arc::new(RwLock::new(None)),
            oauth_account: std::sync::RwLock::new(self.oauth_account_label()),
            credential_mode: Arc::new(RwLock::new(self.credential_mode_snapshot())),
            request_credential: Arc::new(AtomicU8::new(0)),
            max_tokens_override: self.max_tokens_override,
            oauth_session_id: self.oauth_session_id.clone(),
            oauth_preflight_done: Arc::new(AtomicBool::new(
                self.oauth_preflight_done.load(Ordering::Relaxed),
            )),
            direct_transport: self.direct_transport.clone(),
            profile_api_key: self.profile_api_key.clone(),
            profile_models: self.profile_models.clone(),
        })
    }

    async fn invalidate_credentials(&self) {
        self.request_credential.store(0, Ordering::Release);
        let mut cached = self.credentials.write().await;
        *cached = None;
    }

    fn native_result_sender(&self) -> Option<NativeToolResultSender> {
        None // Direct API doesn't use native tool bridge
    }

    /// Split system prompt completion for better cache efficiency
    /// Static content is cached, dynamic content is not
    async fn complete_split(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        system_static: &str,
        system_dynamic: &str,
        _resume_session_id: Option<&str>,
    ) -> Result<EventStream> {
        let (token, is_oauth) = self.get_access_token().await?;
        // Fails closed when the credential's required egress proxy is down.
        let transport = self.egress_transport(is_oauth).await?;
        let client = transport.client_or(&self.client);
        if is_oauth && self.tenant.is_none() {
            ensure_oauth_preflight(
                &client,
                &token,
                &self.oauth_session_id,
                &self.oauth_preflight_done,
            )
            .await?;
        }
        let selected_model = self
            .model
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let model = self
            .model_after_oauth_quota_check(&token, is_oauth, selected_model)
            .await;
        let fast = self.fast_request(&model, &token, is_oauth)?;
        let api_model = strip_1m_suffix(&model).to_string();

        // Format request
        let server_tools = self.server_tools_for_request(
            // OAuth always targets api.anthropic.com, regardless of a gateway
            // base URL configured for API-key use.
            is_oauth || self.first_party_api(),
            tools,
        );
        let tools = native_web_search::without_local_websearch(tools, &server_tools);
        let cache_ttl_1h = is_cache_ttl_1h();
        let api_tools = jcode_provider_anthropic::format_tools(&tools, is_oauth, cache_ttl_1h);
        let (thinking, output_config, temperature) =
            self.build_reasoning_request_parts(&model, is_oauth);
        let (messages, output_config, effort_record) =
            self.plan_effort_controls(messages, &model, is_oauth, &thinking, output_config);
        let (api_messages, cache_boundary) =
            jcode_provider_anthropic::format_messages_for_request_with_boundary(
                &messages,
                is_oauth,
                &api_tools,
                !server_tools.is_empty(),
                system_dynamic,
                cache_ttl_1h,
            );

        let request = ApiRequest {
            model: api_model,
            max_tokens: self.max_tokens_for(&model),
            system: jcode_provider_anthropic::build_system_param(
                system_static,
                is_oauth,
                cache_ttl_1h,
            ),
            messages: api_messages,
            tools: jcode_provider_anthropic::request_tools(api_tools, server_tools),
            tool_choice: jcode_provider_core::tools_forbidden()
                .then_some(jcode_provider_anthropic::ApiToolChoice::None),
            metadata: if is_oauth {
                Some(self.request_metadata())
            } else {
                None
            },
            thinking,
            output_config,
            temperature,
            service_tier: self.current_service_tier_for_model(&model),
            speed: fast
                .as_ref()
                .and_then(fast_mode::Request::mode)
                .map(|_| "fast"),
            stream: true,
            effort_record,
        };

        log_anthropic_canonical_input(
            &model,
            "anthropic_messages_split",
            &request,
            is_oauth,
            true,
            cache_boundary,
        );

        jcode_base::logging::info(&format!(
            "Anthropic transport: HTTPS SSE split stream (oauth={})",
            is_oauth
        ));

        // Create channel for streaming events
        let (tx, rx) = mpsc::channel::<Result<StreamEvent>>(100);

        // Clone what we need for the async task
        let credentials = Arc::clone(&self.credentials);
        let oauth_account_label = self.oauth_refresh_label();
        let oauth_session_id = self.oauth_session_id.clone();
        let model_state = Arc::clone(&self.model);
        let direct_transport = self.direct_transport.clone();
        let retry_settings = reasoning_request::RetrySettings::from_provider(self);

        // Spawn task to handle streaming with retry logic
        let cache_capture = jcode_provider_core::cache_keepalive::Capture::current();
        let stream_task = async move {
            if tx
                .send(Ok(StreamEvent::ConnectionType {
                    connection: "https/sse".to_string(),
                }))
                .await
                .is_err()
            {
                return;
            }
            run_stream_with_retries(
                client,
                transport,
                token,
                is_oauth,
                request,
                tx,
                credentials,
                oauth_account_label,
                model,
                oauth_session_id,
                model_state,
                direct_transport,
                retry_settings,
                fast,
            )
            .await;
        };
        tokio::spawn(jcode_provider_core::cache_keepalive::Capture::scope(
            cache_capture,
            jcode_provider_core::RequestScope::capture().run(stream_task),
        ));

        Ok(Box::pin(ReceiverStream::new(rx)))
    }
}

#[path = "lib_stream_retries.rs"]
mod stream_retries;
use stream_retries::*;
async fn force_refresh_oauth_token(
    credentials: Arc<RwLock<Option<CachedCredentials>>>,
    account_label: &Option<String>,
) -> Result<String> {
    let refresh_from_cache = {
        let cached = credentials.read().await;
        cached
            .as_ref()
            .map(|c| c.refresh_token.clone())
            .filter(|t| !t.is_empty())
    };

    let refresh_token = if let Some(token) = refresh_from_cache {
        token
    } else {
        let loaded = match account_label.as_deref() {
            Some(label) => auth::claude::load_credentials_for_account(label),
            None => auth::claude::load_credentials(),
        }
        .context("Failed to load Claude credentials for forced refresh")?;
        if loaded.refresh_token.is_empty() {
            anyhow::bail!("No refresh token available in Claude credentials");
        }
        loaded.refresh_token
    };

    let result = match account_label.as_deref() {
        Some(label) => oauth::refresh_claude_tokens_for_account(&refresh_token, label).await,
        None => oauth::refresh_claude_tokens(&refresh_token).await,
    };
    let refreshed = match result {
        Ok(refreshed) => refreshed,
        Err(err) => {
            anyhow::bail!("OAuth refresh endpoint rejected the refresh token: {err:#}");
        }
    };

    {
        let mut cached = credentials.write().await;
        *cached = Some(CachedCredentials {
            access_token: refreshed.access_token.clone(),
            refresh_token: refreshed.refresh_token,
            expires_at: refreshed.expires_at,
        });
    }

    Ok(refreshed.access_token)
}

mod cache_keepalive;
mod messages_http;
use messages_http::stream_response;

mod error_classification;
use error_classification::*;

fn anthropic_beta_header_with_thinking(base: &str, thinking_enabled: bool) -> String {
    if thinking_enabled && !base.contains("interleaved-thinking-2025-05-14") {
        format!("{base},interleaved-thinking-2025-05-14")
    } else {
        base.to_string()
    }
}

/// Accumulator for tool_use blocks (input comes in chunks)
struct ToolUseAccumulator {
    input_json: String,
}

/// Parse a single SSE event from the buffer
fn parse_sse_event(buffer: &mut String) -> Option<SseEvent> {
    // Look for complete event (ends with double newline)
    let event_end = buffer.find("\n\n")?;
    let event_str = buffer[..event_end].to_string();
    buffer.drain(..event_end + 2);

    let mut event_type = String::new();
    let mut data = String::new();

    for line in event_str.lines() {
        if let Some(rest) = line.strip_prefix("event: ") {
            event_type = rest.to_string();
        } else if let Some(rest) = jcode_base::util::sse_data_line(line) {
            data = rest.to_string();
        }
    }

    if event_type.is_empty() && data.is_empty() {
        return None;
    }

    Some(SseEvent { event_type, data })
}

/// SSE event from the stream
struct SseEvent {
    event_type: String,
    data: String,
}

/// Mutable accumulator state threaded through [`process_sse_event`] across a
/// single SSE response stream.
#[derive(Default)]
struct SseStreamState {
    current_tool_use: Option<ToolUseAccumulator>,
    /// Server tool block (`server_tool_use`) being streamed. Its input arrives
    /// as `input_json_delta` like a client tool, but the provider runs it, so it
    /// is emitted as a provider-native item instead of a jcode tool call.
    current_server_block: Option<native_web_search::ServerBlockAccumulator>,
    current_thinking_block: bool,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    served_model: Option<String>,
    service_tier: Option<String>,
    fast_requested: bool,
    served_speed: Option<fast_mode::ServedSpeed>,
    cache_creation_5m: Option<u64>,
    cache_creation_1h: Option<u64>,
    /// Lowercased base id of the model we asked for, so `message_start` can flag
    /// a silent server-side substitution (e.g. an unavailable id aliased to a
    /// different model). Empty when unknown (e.g. in unit tests).
    requested_model_base: String,
    /// Set once we have warned about a substitution, so we only warn per stream.
    warned_model_substitution: bool,
}

/// Process an SSE event and return StreamEvents if applicable
fn process_sse_event(
    event: &SseEvent,
    state: &mut SseStreamState,
    is_oauth: bool,
) -> Vec<StreamEvent> {
    let mut events = Vec::new();

    match event.event_type.as_str() {
        "message_start" => {
            // Extract usage from message_start (includes cache info)
            if let Ok(parsed) = serde_json::from_str::<MessageStartEvent>(&event.data) {
                // The server echoes the model that actually served the request.
                // Log it so we can confirm there was no silent server-side
                // substitution (and surface it under JCODE_LOG_SERVED_MODEL).
                if let Some(served) = parsed
                    .message
                    .model
                    .as_deref()
                    .filter(|model| !model.trim().is_empty())
                {
                    if state.served_model.as_deref() != Some(served) {
                        events.push(StreamEvent::ResolvedModel {
                            model: served.to_string(),
                        });
                    }
                    state.served_model = Some(served.to_string());
                    jcode_base::logging::info(&format!("Anthropic served model={}", served));
                    if jcode_env::var("JCODE_LOG_SERVED_MODEL").is_ok() {
                        eprintln!("[anthropic] served model={served}");
                    }
                    // Anthropic can silently alias an unavailable/retired model
                    // id to a different model (observed: claude-fable-5 ->
                    // claude-haiku-4-5). That is a correctness hazard: the user
                    // believes they are on the requested flagship. Warn loudly
                    // once per stream when the served base id differs.
                    let served_base = strip_1m_suffix(served).to_ascii_lowercase();
                    if !state.requested_model_base.is_empty()
                        && !state.warned_model_substitution
                        && served_base != state.requested_model_base
                    {
                        state.warned_model_substitution = true;
                        jcode_base::logging::warn(&format!(
                            "Anthropic served a DIFFERENT model than requested: requested '{}', served '{}'. The requested model is likely unavailable and is being substituted server-side.",
                            state.requested_model_base, served_base
                        ));
                        events.push(StreamEvent::StatusDetail {
                            detail: format!(
                                "⚠ Anthropic served '{}' instead of requested '{}' (requested model unavailable)",
                                served_base, state.requested_model_base
                            ),
                        });
                    }
                }
                if let Some(usage) = parsed.message.usage {
                    usage_recording::update_usage(state, usage);
                }
            }
        }
        "content_block_start" => {
            if let Ok(parsed) = serde_json::from_str::<ContentBlockStartEvent>(&event.data) {
                match parsed.content_block {
                    ApiContentBlockStart::Text { .. } => {
                        // Text block starting - nothing to emit yet
                    }
                    ApiContentBlockStart::Thinking { _thinking, .. } => {
                        state.current_thinking_block = true;
                        events.push(StreamEvent::ThinkingStart);
                        if !_thinking.is_empty() {
                            events.push(StreamEvent::ThinkingDelta(_thinking));
                        }
                    }
                    ApiContentBlockStart::RedactedThinking { data } => {
                        events.extend(sse_types::redacted_thinking(data));
                    }
                    ApiContentBlockStart::ToolUse { id, name } => {
                        let mapped_name = if is_oauth {
                            map_tool_name_from_oauth(&name)
                        } else {
                            name.clone()
                        };
                        // Start accumulating tool use
                        state.current_tool_use = Some(ToolUseAccumulator {
                            input_json: String::new(),
                        });
                        events.push(StreamEvent::ToolUseStart {
                            id,
                            name: mapped_name,
                        });
                    }
                    ApiContentBlockStart::Unknown => {
                        // Server tool blocks are kept verbatim for replay; any
                        // other newer block type is ignored. Parsing succeeded
                        // either way, so the rest of the stream stays intact.
                        match native_web_search::server_block_start(&event.data) {
                            native_web_search::ServerBlockStart::Streaming(acc) => {
                                state.current_server_block = Some(acc);
                            }
                            native_web_search::ServerBlockStart::Complete(item) => {
                                events.push(StreamEvent::ProviderNative {
                                    provider: jcode_message_types::provider_native::PROVIDER_NATIVE_ANTHROPIC
                                        .to_string(),
                                    item,
                                });
                            }
                            native_web_search::ServerBlockStart::Other => {
                                jcode_base::logging::warn(
                                    "Anthropic stream sent an unrecognized content_block_start type; ignoring the block",
                                );
                            }
                        }
                    }
                }
            }
        }
        "content_block_delta" => {
            if let Ok(parsed) = serde_json::from_str::<ContentBlockDeltaEvent>(&event.data) {
                match parsed.delta {
                    ApiDelta::Text { text } => {
                        events.push(StreamEvent::TextDelta(text));
                    }
                    ApiDelta::InputJson { partial_json } => {
                        if let Some(block) = state.current_server_block.as_mut() {
                            block.push_input(&partial_json);
                            return events;
                        }
                        if let Some(tool) = state.current_tool_use.as_mut() {
                            tool.input_json.push_str(&partial_json);
                        }
                        events.push(StreamEvent::ToolInputDelta(partial_json));
                    }
                    ApiDelta::Thinking { thinking } => {
                        events.push(StreamEvent::ThinkingDelta(thinking));
                    }
                    ApiDelta::Signature { signature } => {
                        events.push(StreamEvent::ThinkingSignatureDelta(signature));
                    }
                }
            }
        }
        "content_block_stop" => {
            if let Some(block) = state.current_server_block.take() {
                events.push(StreamEvent::ProviderNative {
                    provider: jcode_message_types::provider_native::PROVIDER_NATIVE_ANTHROPIC
                        .to_string(),
                    item: block.finish(),
                });
                return events;
            }
            // If we were accumulating a tool_use, it's complete now
            if state.current_tool_use.take().is_some() {
                events.push(StreamEvent::ToolUseEnd);
            } else if state.current_thinking_block {
                state.current_thinking_block = false;
                events.push(StreamEvent::ThinkingEnd);
            }
        }
        "message_delta" => {
            if let Ok(parsed) = serde_json::from_str::<MessageDeltaEvent>(&event.data) {
                if let Some(usage) = parsed.usage {
                    usage_recording::update_usage(state, usage);
                }
                if let Some(stop_reason) = parsed.delta.stop_reason {
                    events.push(StreamEvent::MessageEnd {
                        stop_reason: Some(stop_reason),
                    });
                }
            }
        }
        "message_stop" => {
            // Final message stop - we may have already sent MessageEnd via message_delta
        }
        "ping" => {
            // Keepalive. Surface it as a phase event instead of swallowing it:
            // during silent reasoning phases (adaptive thinking with hidden or
            // summarized display) pings can be the only upstream traffic, and
            // downstream consumers (the TUI stall guard) need to see *some*
            // event to know the stream is alive (issue #451).
            events.push(StreamEvent::ConnectionPhase {
                phase: jcode_message_types::ConnectionPhase::Streaming,
            });
        }
        "error" => {
            jcode_base::logging::error("Anthropic stream error (upstream body omitted)");
            events.push(StreamEvent::Error {
                message: event.data.clone(),
                retry_after_secs: None,
            });
        }
        _ => {
            // Unknown event type, ignore
        }
    }

    events
}

// ============================================================================
// API Types
// ============================================================================

#[cfg(test)]
fn build_system_param(system: &str, is_oauth: bool) -> Option<ApiSystem> {
    jcode_provider_anthropic::build_system_param(system, is_oauth, is_cache_ttl_1h())
}

#[cfg(test)]
fn add_message_cache_breakpoint(messages: &mut [ApiMessage]) {
    jcode_provider_anthropic::add_message_cache_breakpoint(messages, is_cache_ttl_1h())
}

mod sse_types;
use sse_types::{
    ApiContentBlockStart, ApiDelta, ContentBlockDeltaEvent, ContentBlockStartEvent,
    MessageDeltaEvent, MessageStartEvent,
};

mod context_window;
mod native_web_search;
#[cfg(test)]
mod native_web_search_sse_tests;

#[cfg(test)]
#[allow(clippy::await_holding_lock)]
#[path = "anthropic_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "late_tool_result_tests.rs"]
mod late_tool_result_tests;

#[cfg(test)]
mod account_failover_tests;

#[cfg(test)]
mod account_binding_tests;

#[cfg(test)]
mod sse_utf8_chunk_tests {
    use super::parse_sse_event;

    /// Regression for #2087: a multibyte character split across transport
    /// chunks must not decode to U+FFFD.
    #[test]
    fn multibyte_char_split_across_chunks_decodes_cleanly() {
        let payload = "event: content_block_delta\ndata: {\"text\":\"你好世界\"}\n\n";
        let bytes = payload.as_bytes();
        let split = payload.find('你').unwrap() + 1; // inside the 3-byte char
        let mut utf8 = jcode_base::util::Utf8StreamDecoder::new();
        let mut buffer = String::new();
        for chunk in [
            &bytes[..split],
            &bytes[split..split + 3],
            &bytes[split + 3..],
        ] {
            buffer.push_str(&utf8.decode(chunk));
        }
        let event = parse_sse_event(&mut buffer).expect("complete event");
        assert!(!event.data.contains('\u{FFFD}'));
        assert!(event.data.contains("你好世界"));
    }
}
