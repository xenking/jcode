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
mod native_proof;
mod reasoning_request;
mod tenant;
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
    ApiContentBlock, ApiMessage, ApiSystem, ApiTool, ToolResultContent, ToolResultContentBlock,
};
use jcode_provider_anthropic::{ApiMetadata, ApiOutputConfig, ApiRequest, ApiThinking};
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
    /// Loopback OAuth endpoint for HTTP regressions. Production always uses
    /// the fixed OAuth URL or the tenant's `api_url`.
    #[cfg(any(test, feature = "test-support"))]
    oauth_api_url: Option<String>,
    tenant: bool,
    /// An explicit set_model pins even a previously automatic tenant route.
    tenant_model_fallback: Arc<AtomicBool>,
    headers: std::result::Result<HeaderMap, String>,
    auth_mode: String,
    auth_header: String,
}

fn direct_oauth_fixture(#[allow(unused_variables)] transport: &DirectTransportConfig) -> bool {
    #[cfg(any(test, feature = "test-support"))]
    {
        transport.oauth_api_url.is_some()
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        false
    }
}

impl DirectTransportConfig {
    fn from_env() -> Self {
        Self {
            api_url: direct_api_url(),
            #[cfg(test)]
            api_fixture_url: None,
            #[cfg(any(test, feature = "test-support"))]
            oauth_api_url: None,
            tenant: false,
            tenant_model_fallback: Arc::default(),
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
    let (Some(device_id), Some(account_uuid), Some(organization_uuid), Some(email_address)) = (
        official.device_id,
        official.account_uuid,
        official.organization_uuid,
        official.email_address,
    ) else {
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.swap(true, Ordering::Relaxed) {
            jcode_base::logging::warn(
                "Skipping Claude OAuth preflight: ~/.claude.json lacks userID, accountUuid, organizationUuid or emailAddress",
            );
        }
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

use jcode_provider_core::transport::{MAX_ATTEMPTS as MAX_RETRIES, RETRY_BASE_DELAY_MS};

/// Attempt budget for pure transport faults (connection reset, DNS failure,
/// HTTP/2 stream error). A Wi-Fi roam or DHCP renewal takes several seconds to
/// settle, so the ~3s that [`MAX_RETRIES`] covers can fall entirely inside one
/// blip. Six attempts back off ~1s, 2s, 4s, 8s, 16s (~31s of waiting).
const TRANSPORT_MAX_RETRIES: u32 = 6;

/// Extended transport retries stop once this much time has passed since the
/// first failure, so slow per-attempt timeouts cannot stall a turn for minutes.
const TRANSPORT_RETRY_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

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
    catalog_default: jcode_provider_core::CatalogDefault,
    reasoning_effort: Arc<std::sync::RwLock<Option<String>>>,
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

    fn best_available_opus_model(exclude: &str, scope: &str) -> Option<String> {
        let config = jcode_base::config::Config::load().provider;
        jcode_base::provider::known_anthropic_model_ids_for_scope(scope)
            .into_iter()
            .filter(|model| {
                let key = strip_1m_suffix(model).to_ascii_lowercase();
                key.contains("claude-opus")
                    && !config.failover_model_excluded(model)
                    && strip_1m_suffix(model) != strip_1m_suffix(exclude)
                    && !anthropic_model_is_retired(model)
            })
            .min_by_key(|model| anthropic_model_quality_rank(model))
    }

    fn fallback_for_model_scoped_usage(
        selected_model: &str,
        usage: &jcode_base::usage::UsageData,
        scope: &str,
    ) -> Option<String> {
        (selected_model.to_ascii_lowercase().contains("fable")
            && usage.model_scoped_exhausted(selected_model))
        .then(|| Self::best_available_opus_model(selected_model, scope))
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
        let scope = self.catalog_scope_for_route(true);
        let Some(fallback) = Self::fallback_for_model_scoped_usage(&selected_model, &usage, &scope)
        else {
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
        let credential_mode = AnthropicCredentialMode::from_runtime_env(
            jcode_provider_core::DualAuthProvider::Anthropic,
        );
        let direct_transport = DirectTransportConfig::from_env();
        let profile_api_key = jcode_env::var_os("JCODE_ANTHROPIC_API_BASE")
            .map(|_| load_anthropic_api_key().map_err(|err| format!("{err:#}")));
        let profile_models = active_anthropic_profile_models();
        let override_model = jcode_env::var("JCODE_ANTHROPIC_MODEL")
            .ok()
            .or_else(|| Self::is_usage_exhausted().then(|| "claude-sonnet-5-6".to_owned()));
        let automatic = override_model.is_none()
            && direct_transport.api_url == API_URL
            && profile_api_key.is_none()
            && profile_models.is_none();
        let model = if automatic {
            catalog::cached_default_model(credential_mode)
        } else {
            override_model
        }
        .unwrap_or_else(|| DEFAULT_MODEL.to_owned());

        // Trigger background usage fetch so extra_usage is known before first API call
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async {
                    jcode_base::usage::get().await;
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
            .and_then(Self::normalize_reasoning_effort);

        Self {
            tenant: None,
            client: jcode_provider_core::shared_http_client(),
            model: Arc::new(std::sync::RwLock::new(model)),
            catalog_default: jcode_provider_core::CatalogDefault::new(automatic),
            reasoning_effort: Arc::new(std::sync::RwLock::new(reasoning_effort)),
            fast: fast_mode::FastState::default(),
            oauth_account: std::sync::RwLock::new(None),
            credentials: Arc::new(RwLock::new(None)),
            credential_mode: Arc::new(RwLock::new(credential_mode)),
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

    fn normalize_reasoning_effort(raw: &str) -> Option<String> {
        let value = raw.trim().to_ascii_lowercase();
        if value.is_empty() || matches!(value.as_str(), "default" | "auto") {
            return None;
        }
        match value.as_str() {
            "off" | "disabled" => Some("none".to_string()),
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

    fn stored_reasoning_effort(&self) -> Option<String> {
        self.reasoning_effort
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    /// Output-token budget for `model`: an explicit env override when set,
    /// otherwise the model's published maximum. A flat default would clamp
    /// 128K-output models to 32K and truncate long agentic turns mid-tool-call.
    fn max_tokens_for(&self, model: &str) -> u32 {
        self.max_tokens_override
            .unwrap_or_else(|| jcode_provider_core::anthropic::anthropic_max_output_tokens(model))
    }

    fn show_thinking(&self) -> bool {
        self.tenant.is_none() && jcode_base::config::config().display.show_thinking
    }

    fn build_reasoning_request_parts(
        &self,
        model: &str,
        is_oauth: bool,
    ) -> (Option<ApiThinking>, Option<ApiOutputConfig>, Option<f32>) {
        reasoning_request::request_parts(
            model,
            is_oauth,
            self.show_thinking(),
            self.request_reasoning_effort().as_deref(),
        )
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

    fn oauth_account_identities() -> Option<Vec<auth::claude::AnthropicAccount>> {
        match auth::claude::list_accounts() {
            Ok(accounts) => Some(accounts),
            Err(error) => {
                jcode_base::logging::warn(&format!(
                    "Cannot read Anthropic OAuth account identities: {error:#}"
                ));
                None
            }
        }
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
        catalog::local_scope_for_route(oauth, self.oauth_account_label().as_deref())
    }

    async fn get_oauth_access_token(&self) -> Result<(String, bool)> {
        if let Some(spec) = &self.tenant {
            anyhow::ensure!(spec.oauth, "tenant credential is API key, not OAuth");
            return Ok((spec.access_token.clone(), true));
        }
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
        self.set_credential_mode_inner(mode, true)
    }

    fn set_credential_mode_inner(
        &self,
        mode: AnthropicCredentialMode,
        publish_identity: bool,
    ) -> Result<()> {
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
        if publish_identity {
            if let Some(route) = mode.auth_route(jcode_provider_core::DualAuthProvider::Anthropic) {
                jcode_base::env::set_var("JCODE_RUNTIME_PROVIDER", route.runtime_provider_key());
            }
            jcode_base::auth::AuthStatus::invalidate_cached_status();
        }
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
mod canonical_input_tests;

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
        resume_session_id: Option<&str>,
    ) -> Result<EventStream> {
        self.stream_messages(messages, tools, system, None, resume_session_id)
            .await
    }

    fn model(&self) -> String {
        self.model
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn catalog_default_pending(&self) -> bool {
        self.catalog_default.pending()
    }

    fn mark_catalog_default_for(&self, model: &str) {
        let current = self.model.read().unwrap_or_else(|p| p.into_inner());
        if *current == model {
            self.catalog_default.set_pending(true);
        }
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

    fn implicit_oauth_account_label(&self) -> Option<String> {
        if self.tenant.is_some() {
            return None;
        }
        // Requests reload the effective credential on every turn. The
        // cached identity still describes the last response for display.
        let Ok(loaded) = self.load_oauth_credentials() else {
            jcode_base::logging::debug(
                "No readable OAuth credentials for Anthropic account matching",
            );
            return None;
        };
        let (access, refresh) = (&loaded.access_token, &loaded.refresh_token);
        let mut matches = Self::oauth_account_identities()?
            .into_iter()
            .filter(|account| {
                (!access.is_empty() && *access == account.access)
                    || (!refresh.is_empty() && *refresh == account.refresh)
            });
        let first = matches.next()?;
        matches.next().is_none().then_some(first.label)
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
        let accounts = Self::oauth_account_identities()?;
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

    fn set_session_credential_mode(&self, mode: jcode_provider_core::CredentialMode) -> Result<()> {
        self.set_credential_mode_inner(mode, false)
    }

    fn set_model(&self, model: &str) -> Result<()> {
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
        self.direct_transport
            .tenant_model_fallback
            .store(false, Ordering::Release);
        {
            let mut current = self.model.write().unwrap_or_else(|p| p.into_inner());
            self.catalog_default.set_pending(false);
            *current = model.to_string();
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
        jcode_base::provider::known_anthropic_model_ids()
    }

    fn available_models_display(&self) -> Vec<String> {
        self.available_models_for_switching()
    }

    fn reasoning_effort(&self) -> Option<String> {
        let model = self.model();
        if !jcode_provider_core::anthropic_reasoning_caps(&model).supports_reasoning_effort() {
            return None;
        }
        let stored = self.stored_reasoning_effort();
        Some(
            reasoning_request::effective_effort(&model, stored.as_deref())
                .unwrap_or("none")
                .to_owned(),
        )
    }

    fn set_reasoning_effort(&self, effort: &str) -> Result<()> {
        let normalized = Self::normalize_reasoning_effort(effort);
        if normalized.is_none()
            && !matches!(
                effort.trim().to_ascii_lowercase().as_str(),
                "" | "auto" | "default"
            )
        {
            anyhow::bail!("Unsupported Anthropic reasoning effort '{effort}'");
        }
        if let Some(level) = normalized.as_deref() {
            let levels = self.available_efforts();
            if !(levels.contains(&level) || level == "none" && levels.contains(&"low")) {
                anyhow::bail!(
                    "Unsupported reasoning effort '{level}' for {}",
                    self.model()
                );
            }
        }
        *self
            .reasoning_effort
            .write()
            .unwrap_or_else(|error| error.into_inner()) = normalized;
        Ok(())
    }

    fn available_efforts(&self) -> Vec<&'static str> {
        jcode_provider_core::anthropic_selectable_efforts(&self.model())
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
        (self.speed_mode() == SpeedMode::Fast).then(|| "priority".into())
    }

    fn set_service_tier(&self, tier: &str) -> Result<()> {
        match tier.trim().to_ascii_lowercase().as_str() {
            "priority" => self.set_speed_mode(SpeedMode::Fast),
            "" | "default" | "off" | "standard" | "standard_only" => {
                self.set_speed_mode(SpeedMode::Standard)
            }
            _ => anyhow::bail!("Unsupported Anthropic service tier '{tier}'"),
        }
    }

    fn available_service_tiers(&self) -> Vec<&'static str> {
        if self.fast_target(&self.model()).is_some() {
            vec!["off", "priority"]
        } else {
            vec![]
        }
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
        let selected = self.model.read().unwrap_or_else(|p| p.into_inner());
        let catalog_default = self.catalog_default.clone();
        let model = selected.clone();
        drop(selected);
        Arc::new(Self {
            tenant: self.tenant.clone(),
            client: self.client.clone(),
            model: Arc::new(std::sync::RwLock::new(model)),
            catalog_default,
            reasoning_effort: Arc::new(std::sync::RwLock::new(self.stored_reasoning_effort())),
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
            direct_transport: DirectTransportConfig {
                tenant_model_fallback: Arc::new(AtomicBool::new(
                    self.direct_transport
                        .tenant_model_fallback
                        .load(Ordering::Acquire),
                )),
                ..self.direct_transport.clone()
            },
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
        resume_session_id: Option<&str>,
    ) -> Result<EventStream> {
        self.stream_messages(
            messages,
            tools,
            system_static,
            Some(system_dynamic),
            resume_session_id,
        )
        .await
    }
}

impl AnthropicProvider {
    async fn stream_messages(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        system_static: &str,
        system_dynamic: Option<&str>,
        resume_session_id: Option<&str>,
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
        let selected_model = self.model_for_submission(is_oauth, messages, resume_session_id);
        let model = self
            .model_after_oauth_quota_check(&token, is_oauth, selected_model)
            .await;
        let fast = self.fast_request(&model, &token, is_oauth)?;
        let api_model = strip_1m_suffix(&model).to_string();
        let mut proof = (native_proof::Proof::enabled()
            && !direct_oauth_fixture(&self.direct_transport))
        .then(|| {
            native_proof::Proof::load(
                is_oauth,
                transport.is_proxied(),
                self.direct_transport.tenant,
                jcode_base::provider::request_compression_mode(),
            )
        })
        .flatten();
        let control = proof
            .as_ref()
            .and_then(|_| jcode_base::compaction::native_proof::control_for(messages));

        let server_tools = self.server_tools_for_request(
            // OAuth always targets api.anthropic.com, regardless of a gateway
            // base URL configured for API-key use.
            is_oauth || self.first_party_api(),
            tools,
        );
        let tools = native_web_search::without_local_websearch(tools, &server_tools);
        let cache_ttl_1h = self.request_cache_ttl_1h();
        let api_tools = jcode_provider_anthropic::format_tools(&tools, is_oauth, cache_ttl_1h);
        let (thinking, output_config, temperature) =
            self.build_reasoning_request_parts(&model, is_oauth);
        let dynamic = system_dynamic.unwrap_or_default();
        let control_messages = control.as_ref().map(|messages| {
            let (messages, output_config, _) = self.plan_effort_controls(
                messages,
                &model,
                is_oauth,
                &thinking,
                output_config.clone(),
            );
            let (messages, _) = jcode_provider_anthropic::format_messages_for_request_with_boundary(
                &messages,
                is_oauth,
                &api_tools,
                !server_tools.is_empty(),
                dynamic,
                cache_ttl_1h,
            );
            (messages, output_config)
        });
        let (messages, output_config, effort_record) =
            self.plan_effort_controls(messages, &model, is_oauth, &thinking, output_config);
        let (api_messages, cache_boundary) =
            jcode_provider_anthropic::format_messages_for_request_with_boundary(
                &messages,
                is_oauth,
                &api_tools,
                !server_tools.is_empty(),
                dynamic,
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
            service_tier: None,
            speed: fast
                .as_ref()
                .filter(|request| request.block().is_none())
                .map(|_| "fast"),
            stream: true,
            effort_record,
        };

        if let (Some(proof), Some((messages, output_config))) = (&mut proof, control_messages) {
            proof.control = Some(ApiRequest {
                messages,
                output_config,
                ..request.clone()
            });
        }

        log_anthropic_canonical_input(
            &model,
            if system_dynamic.is_some() {
                "anthropic_messages_split"
            } else {
                "anthropic_messages"
            },
            &request,
            is_oauth,
            system_dynamic.is_some(),
            cache_boundary,
        );

        jcode_base::logging::info(&format!(
            "Anthropic transport: HTTPS SSE stream (oauth={is_oauth}, split={})",
            system_dynamic.is_some()
        ));

        let (tx, rx) = mpsc::channel::<Result<StreamEvent>>(100);

        let credentials = Arc::clone(&self.credentials);
        let oauth_account_label = self.oauth_refresh_label();
        let oauth_session_id = self.oauth_session_id.clone();
        let model_state = Arc::clone(&self.model);
        let direct_transport = self.direct_transport.clone();
        let retry_settings = reasoning_request::RetrySettings::from_provider(self);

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
                proof,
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

#[path = "sse_event_processing.rs"]
mod sse_event_processing;
use sse_event_processing::process_sse_event;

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
        let split = payload.find('你').unwrap() + 1;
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
