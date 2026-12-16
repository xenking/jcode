#![cfg_attr(not(test), deny(unsafe_code))]
//! OpenAI provider runtime (Codex OAuth + API key, Responses API over SSE and
//! persistent WebSocket), moved out of `jcode-base` so provider edits compile
//! only this crate plus a binary relink instead of rebuilding the
//! base -> app-core -> tui spine. The binary's composition root registers
//! [`OpenAIProvider`] with `jcode_base::provider::external` at startup.
//!
//! Model-catalog/account-availability state stays in `jcode_base::provider`
//! (it is shared vocabulary for routing), as does the pure request shaping in
//! `jcode_base::provider::openai_request`.
// Tests hold the std env/home serialization lock across awaits on purpose.
#![cfg_attr(test, allow(clippy::await_holding_lock))]

use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::{FutureExt, SinkExt, StreamExt as FuturesStreamExt};
use jcode_base::auth::codex::CodexCredentials;
use jcode_base::auth::oauth;
use jcode_base::provider::openai_request::{
    build_responses_input, build_tools, insert_additional_tools,
};
#[cfg(test)]
use jcode_message_types::TOOL_OUTPUT_MISSING_TEXT;
use jcode_message_types::{Message as ChatMessage, StreamEvent, ToolDefinition};
use jcode_provider_core::{EventStream, Provider};

#[cfg(test)]
const OPENAI_API_BASE: &str = "https://api.openai.com/v1";
use reqwest::header::HeaderValue;
use reqwest::{Client, StatusCode};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex, RwLock as StdRwLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

mod model_selection;
mod openai_ws_connect;
mod persistent_reasoning;
mod response_request;
mod responses_effort;
mod speed;
mod video;
#[cfg(test)]
use openai_ws_connect::connect_ws;
use openai_ws_connect::connect_ws_via;
#[cfg(test)]
mod egress_tests;
mod native_compaction;
mod openai_retry_diagnostics;
mod openai_stream_cancellation;
mod openai_stream_diagnostics;

const CHATGPT_API_BASE: &str = "https://chatgpt.com/backend-api/codex";
const RESPONSES_PATH: &str = "responses";
const DEFAULT_MODEL: &str = jcode_provider_core::DEFAULT_OPENAI_MODEL;
/// `originator` header for ChatGPT-login (Codex backend) requests.
///
/// This used to be `codex_cli_rs` to look like the official Codex CLI. Live
/// probes on 2026-11-05 against chatgpt.com/backend-api/codex (HTTPS and
/// websocket, two ChatGPT accounts, gpt-5.6-sol and gpt-6-astra) showed
/// `codex_cli_rs`, `jcode` and no originator at all are all accepted and get
/// identical `x-codex-plan-type` / `x-codex-active-limit` / usage headers, so
/// Jcode now identifies itself. See
/// docs/ANTHROPIC_OAUTH_IDENTITY_PROBE_2026_11_05.md.
const ORIGINATOR: &str = "jcode";

pub(crate) const CHATGPT_WEB_MODEL: &str = jcode_provider_core::CHATGPT_WEB_MODEL;

use model_capabilities::{
    is_chatgpt_web_model, model_supports_additional_tools, model_supports_image_generation,
};
mod model_capabilities;

use jcode_provider_core::transport::{MAX_ATTEMPTS as MAX_RETRIES, RETRY_BASE_DELAY_MS};

const WEBSOCKET_UPGRADE_REQUIRED_ERROR: StatusCode = StatusCode::UPGRADE_REQUIRED;
const WEBSOCKET_CONNECT_TIMEOUT_SECS: u64 = 8;
/// Maximum age of a persistent WebSocket connection before forcing reconnect
const WEBSOCKET_PERSISTENT_MAX_AGE_SECS: u64 = 3000; // 50 min (server limit is 60 min)
/// Default idle window after which we reconnect instead of reusing the socket.
///
/// Raised from the original 90s. Tearing the socket down loses the server-side
/// `previous_response_id` chain, so the next turn must re-send the full
/// conversation and relies on OpenAI prefix-hash routing, which frequently
/// lands on a cold machine (observed zero cache reads). The lightweight
/// healthcheck ping below (1.5s timeout) is the real liveness probe, so for
/// typical interactive pauses we prefer to confirm-and-reuse the live socket
/// and keep the warm cache. Dead/half-closed sockets are still detected by the
/// ping and reconnect gracefully, and `WEBSOCKET_PERSISTENT_MAX_AGE_SECS` still
/// caps total connection lifetime. Tunable via
/// `JCODE_OPENAI_WS_IDLE_RECONNECT_SECS` (0 disables the idle reconnect entirely,
/// relying solely on the healthcheck + max-age cap).
const WEBSOCKET_PERSISTENT_IDLE_RECONNECT_SECS_DEFAULT: u64 = 600; // 10 min
/// If a persistent socket has been idle for a while, send a lightweight ping
/// before reuse so we can proactively detect half-closed connections.
const WEBSOCKET_PERSISTENT_HEALTHCHECK_IDLE_SECS: u64 = 15;
/// Keep an otherwise-idle response chain alive while it remains within the
/// configured reuse window. OpenAI commonly closes quiet sockets after roughly
/// 60-90 seconds; waiting until the next user request to ping is therefore too
/// late and forces a cold full-prompt resend.
const WEBSOCKET_PERSISTENT_KEEPALIVE_INTERVAL_SECS: u64 = 30;

/// Resolved idle-reconnect threshold (seconds), read once from the environment.
/// `Some(secs)` means reconnect after that idle duration; `None` means never
/// force a reconnect on idle alone (healthcheck + max-age still apply).
static WEBSOCKET_PERSISTENT_IDLE_RECONNECT_SECS: LazyLock<Option<u64>> = LazyLock::new(|| {
    match jcode_env::var("JCODE_OPENAI_WS_IDLE_RECONNECT_SECS") {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(0) => {
                jcode_base::logging::info(
                    "OpenAI persistent WS idle reconnect disabled (JCODE_OPENAI_WS_IDLE_RECONNECT_SECS=0); relying on healthcheck + max-age",
                );
                None
            }
            Ok(secs) => {
                jcode_base::logging::info(&format!(
                    "OpenAI persistent WS idle reconnect threshold set to {}s (JCODE_OPENAI_WS_IDLE_RECONNECT_SECS)",
                    secs
                ));
                Some(secs)
            }
            Err(_) => {
                jcode_base::logging::info(&format!(
                    "Warning: invalid JCODE_OPENAI_WS_IDLE_RECONNECT_SECS '{}'; using default {}s",
                    raw, WEBSOCKET_PERSISTENT_IDLE_RECONNECT_SECS_DEFAULT
                ));
                Some(WEBSOCKET_PERSISTENT_IDLE_RECONNECT_SECS_DEFAULT)
            }
        },
        Err(_) => Some(WEBSOCKET_PERSISTENT_IDLE_RECONNECT_SECS_DEFAULT),
    }
});
const WEBSOCKET_PERSISTENT_HEALTHCHECK_TIMEOUT_MS: u64 = 1500;
const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 32_768;
static WEBSOCKET_COOLDOWNS: LazyLock<Arc<RwLock<HashMap<String, Instant>>>> =
    LazyLock::new(|| Arc::new(RwLock::new(HashMap::new())));
static WEBSOCKET_FAILURE_STREAKS: LazyLock<Arc<RwLock<HashMap<String, u32>>>> =
    LazyLock::new(|| Arc::new(RwLock::new(HashMap::new())));
static WEBSOCKET_PING_ID: AtomicU64 = AtomicU64::new(1);

#[expect(
    clippy::upper_case_acronyms,
    reason = "transport names mirror user-facing configuration values like https and websocket"
)]
#[derive(Clone, Copy)]
enum OpenAITransportMode {
    Auto,
    WebSocket,
    HTTPS,
}

impl OpenAITransportMode {
    fn for_request(self, request: &Value) -> Self {
        // Only the HTTP path can recover a rejected hosted clock before
        // streaming. Apply this before both socket reuse and fresh connects.
        if persistent_reasoning::enabled(request) {
            Self::HTTPS
        } else {
            self
        }
    }

    fn from_config(raw: Option<&str>) -> Self {
        let Some(raw) = raw else {
            return Self::Auto;
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Self::Auto,
            "websocket" | "ws" | "wss" => Self::WebSocket,
            "https" | "http" | "sse" => Self::HTTPS,
            other => {
                jcode_base::logging::warn(&format!(
                    "Unknown JCODE_OPENAI_TRANSPORT '{}'; using auto. Use: auto, websocket, or https.",
                    other
                ));
                Self::Auto
            }
        }
    }

    fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::WebSocket => "websocket",
            Self::HTTPS => "https",
        }
    }
}

mod stream_failure;
use stream_failure::OpenAIStreamFailure;

#[expect(
    clippy::upper_case_acronyms,
    reason = "transport names mirror user-facing configuration values like https and websocket"
)]
#[derive(Clone, Copy)]
enum OpenAITransport {
    WebSocket,
    HTTPS,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenAINativeCompactionMode {
    Auto,
    Explicit,
    Off,
}

/// Shared dual-auth credential pin (see `jcode_provider_core::CredentialMode`).
/// The OpenAI-specific alias is kept so existing call sites read naturally.
pub(crate) use jcode_provider_core::CredentialMode as OpenAICredentialMode;

/// Load Codex credentials for the given credential pin.
pub(crate) fn load_credentials_for_mode(mode: OpenAICredentialMode) -> Result<CodexCredentials> {
    match mode {
        OpenAICredentialMode::Auto => jcode_base::auth::codex::load_credentials(),
        OpenAICredentialMode::OAuth => jcode_base::auth::codex::load_oauth_credentials(),
        OpenAICredentialMode::ApiKey => jcode_base::auth::codex::load_api_key_credentials(),
    }
}

impl OpenAINativeCompactionMode {
    fn from_config(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Self::Auto,
            "explicit" | "manual" => Self::Explicit,
            "off" | "disabled" | "none" => Self::Off,
            other => {
                jcode_base::logging::warn(&format!(
                    "Unknown OpenAI native compaction mode '{}'; using auto. Use: auto, explicit, or off.",
                    other
                ));
                Self::Auto
            }
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Explicit => "explicit",
            Self::Off => "off",
        }
    }
}

impl OpenAITransport {
    fn as_str(self) -> &'static str {
        match self {
            Self::WebSocket => "websocket",
            Self::HTTPS => "https",
        }
    }
}

fn log_openai_stream_lifecycle(
    level: jcode_base::logging::LogLevel,
    phase: &str,
    fields: impl FnOnce() -> Vec<(&'static str, String)>,
) {
    if level.is_enabled() {
        let owned = [
            ("phase", phase.to_owned()),
            ("provider", "openai".to_owned()),
        ]
        .into_iter()
        .chain(fields());
        jcode_base::logging::event(level, "PROVIDER_STREAM_LIFECYCLE", owned);
    }
}

fn openai_request_model(request: &Value) -> String {
    request
        .get("model")
        .and_then(|model| model.as_str())
        .unwrap_or("unknown")
        .to_string()
}

/// Persistent WebSocket connection state for incremental continuation.
/// Keeps the connection alive across turns so we can use `previous_response_id`
/// to send only new items instead of the full conversation each turn.
struct PersistentWsState {
    ws_stream: openai_ws_connect::OpenAIWs,
    /// Actual handshake identity. Never logged. Forks can update shared
    /// credentials without directly clearing this provider's private socket.
    identity: (String, Option<String>, String, Option<String>),
    /// Cache affinity used by the handshake. A session rebind must reconnect.
    cache_key: Option<String>,
    last_response_id: String,
    connected_at: Instant,
    last_activity_at: Instant,
    /// Last completed model response. Unlike `last_activity_at`, background
    /// ping/pong traffic does not advance this, so the configured idle lifetime
    /// still bounds how long an unused session retains a socket.
    last_response_completed_at: Instant,
    /// Number of messages sent in this conversation chain
    message_count: usize,
    /// Number of items we sent in the last full request (for detecting conversation changes)
    last_input_item_count: usize,
    /// Fingerprints of the last canonical full input. A larger input can still
    /// rewrite earlier items (for example, when tool outputs are reordered).
    /// A count alone is not a safe continuation cursor in that case.
    last_input_item_hashes: Vec<u64>,
    last_request_options: Option<Value>,
    turn_state: Arc<StdMutex<Option<String>>>,
    /// Actual output of the previous response, used to remove only server-owned replay.
    last_response_output: Vec<Value>,
}

type PersistentWsSlot = Mutex<Option<PersistentWsState>>;

#[derive(Default)]
struct WsReconnectTracker {
    generation: AtomicU64,
    pending: StdMutex<Option<WsReconnectEvidence>>,
}

struct WsReconnectEvidence {
    generation: u64,
    identity: (String, Option<String>, String, Option<String>),
    cache_key: Option<String>,
}

impl WsReconnectTracker {
    fn record(&self, generation: u64, state: &PersistentWsState) {
        if state.message_count > 0 {
            *self.pending.lock().unwrap_or_else(|p| p.into_inner()) = Some(WsReconnectEvidence {
                generation,
                identity: state.identity.clone(),
                cache_key: state.cache_key.clone(),
            });
        }
    }
}

static RESPONSE_TRANSPORT_ADMISSION: LazyLock<Arc<RwLock<()>>> =
    LazyLock::new(|| Arc::new(RwLock::new(())));

/// Holds Responses transport admission closed until dropped.
pub struct ResponseTransportFreeze {
    _guard: tokio::sync::OwnedRwLockWriteGuard<()>,
}

/// Freeze new Responses work only if no completion or prewarm is in flight.
/// Hold the returned guard through the final live-socket probe and cutover.
/// `None` means work is active or another cutover already holds the freeze.
pub fn try_freeze_response_transports() -> Option<ResponseTransportFreeze> {
    Arc::clone(&RESPONSE_TRANSPORT_ADMISSION)
        .try_write_owned()
        .ok()
        .map(|guard| ResponseTransportFreeze { _guard: guard })
}

static LIVE_RESPONSE_SOCKETS: LazyLock<StdMutex<Vec<Weak<PersistentWsSlot>>>> =
    LazyLock::new(|| StdMutex::new(Vec::new()));

fn registered_persistent_ws() -> Arc<PersistentWsSlot> {
    let slot = Arc::new(Mutex::new(None));
    let mut slots = LIVE_RESPONSE_SOCKETS
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    slots.retain(|slot| slot.strong_count() > 0);
    slots.push(Arc::downgrade(&slot));
    slot
}

/// Returns a retry hint while a Responses socket may still be in use.
///
/// This is a process-local observation, not an admission lock. Callers must
/// prevent new requests from starting before using a clear result for cutover.
/// A busy slot is conservatively treated as live. The duration is only a hint:
/// activity, keepalive scheduling, and connection failures can change it.
pub fn live_response_socket_retry_after() -> Option<Duration> {
    let mut slots = LIVE_RESPONSE_SOCKETS
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    response_socket_retry_after(&mut slots)
}

fn response_socket_retry_after(slots: &mut Vec<Weak<PersistentWsSlot>>) -> Option<Duration> {
    let mut retry = None::<Duration>;
    slots.retain(|weak| {
        let Some(slot) = weak.upgrade() else {
            return false;
        };
        let delay = match slot.try_lock() {
            Err(_) => Some(Duration::from_secs(1)),
            Ok(guard) => guard.as_ref().map(|state| {
                let age = Duration::from_secs(WEBSOCKET_PERSISTENT_MAX_AGE_SECS)
                    .saturating_sub(state.connected_at.elapsed());
                let idle = WEBSOCKET_PERSISTENT_IDLE_RECONNECT_SECS.map(|seconds| {
                    Duration::from_secs(seconds)
                        .saturating_sub(state.last_response_completed_at.elapsed())
                });
                age.min(idle.unwrap_or(age)).max(Duration::from_secs(1))
            }),
        };
        if let Some(delay) = delay {
            retry = Some(retry.map_or(delay, |current| current.min(delay)));
        }
        true
    });
    retry
}

fn persistent_request_options(request: &Value) -> Value {
    Value::Object(
        request
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(key, _)| {
                !matches!(
                    key.as_str(),
                    "input"
                        | "type"
                        | "previous_response_id"
                        | "client_metadata"
                        | "stream"
                        | "background"
                        | "generate"
                )
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
}

fn cache_request_options_hash(request: &Value) -> u64 {
    // System/tools are compared independently; do not encode them twice.
    let settings: serde_json::Map<_, _> = request
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| {
            !matches!(
                key.as_str(),
                "input"
                    | "type"
                    | "previous_response_id"
                    | "client_metadata"
                    | "stream"
                    | "background"
                    | "generate"
                    | "instructions"
                    | "tools"
                    | "prompt_cache_options"
            )
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    jcode_provider_core::fingerprint::stable_hash_json(&Value::Object(settings))
}

fn capture_turn_state(turn_state: &StdMutex<Option<String>>, value: Option<&str>) {
    if let Some(value) = value.filter(|value| !value.is_empty()) {
        let mut state = turn_state.lock().unwrap_or_else(|p| p.into_inner());
        if state.is_none() {
            *state = Some(value.to_owned());
        }
    }
}

fn observe_turn_state(event: &Value, turn_state: &StdMutex<Option<String>>) {
    if event["type"] != "response.metadata" {
        return;
    }
    let Some(headers) = event["headers"].as_object() else {
        return;
    };
    let value = headers.iter().find_map(|(name, value)| {
        if !name.eq_ignore_ascii_case("x-codex-turn-state") {
            return None;
        }
        value
            .as_str()
            .or_else(|| value.as_array()?.first()?.as_str())
    });
    capture_turn_state(turn_state, value);
}

#[derive(Debug, PartialEq, Eq)]
enum PersistentWsHealth {
    Healthy,
    Reconnect {
        reset_reason: &'static str,
        detail: String,
    },
}

fn next_persistent_ws_ping_payload() -> Vec<u8> {
    WEBSOCKET_PING_ID
        .fetch_add(1, AtomicOrdering::Relaxed)
        .to_be_bytes()
        .to_vec()
}

#[derive(Debug, Clone)]
struct PersistentWsDiagSnapshot {
    present: bool,
    connected_age_ms: Option<u128>,
    idle_age_ms: Option<u128>,
    message_count: Option<usize>,
    last_input_item_count: Option<usize>,
    previous_response_id_present: Option<bool>,
}

impl PersistentWsDiagSnapshot {
    fn absent() -> Self {
        Self {
            present: false,
            connected_age_ms: None,
            idle_age_ms: None,
            message_count: None,
            last_input_item_count: None,
            previous_response_id_present: None,
        }
    }

    fn log_fields(&self) -> String {
        if !self.present {
            return "persistent_ws=absent".to_string();
        }

        format!(
            "persistent_ws=present connected_age_ms={} idle_age_ms={} message_count={} last_input_items={} previous_response_id_present={}",
            self.connected_age_ms
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            self.idle_age_ms
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            self.message_count
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            self.last_input_item_count
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            self.previous_response_id_present
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
        )
    }
}

impl PersistentWsState {
    fn diag_snapshot(&self) -> PersistentWsDiagSnapshot {
        PersistentWsDiagSnapshot {
            present: true,
            connected_age_ms: Some(self.connected_at.elapsed().as_millis()),
            idle_age_ms: Some(self.last_activity_at.elapsed().as_millis()),
            message_count: Some(self.message_count),
            last_input_item_count: Some(self.last_input_item_count),
            previous_response_id_present: Some(!self.last_response_id.is_empty()),
        }
    }
}

mod ws_input;
use ws_input::*;

mod ws_idle_policy;
#[cfg(test)]
use ws_idle_policy::idle_requires_reconnect_with;
use ws_idle_policy::{persistent_ws_idle_needs_healthcheck, persistent_ws_idle_requires_reconnect};

async fn emit_connection_phase(
    tx: &mpsc::Sender<Result<StreamEvent>>,
    phase: jcode_message_types::ConnectionPhase,
) {
    let _ = tx.send(Ok(StreamEvent::ConnectionPhase { phase })).await;
}

async fn emit_status_detail(tx: &mpsc::Sender<Result<StreamEvent>>, detail: impl Into<String>) {
    let _ = tx
        .send(Ok(StreamEvent::StatusDetail {
            detail: detail.into(),
        }))
        .await;
}

fn format_status_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs >= 3600 {
        let hours = secs / 3600;
        let mins = (secs % 3600) / 60;
        format!("{}h {}m", hours, mins)
    } else if secs >= 60 {
        let mins = secs / 60;
        let rem_secs = secs % 60;
        format!("{}m {}s", mins, rem_secs)
    } else {
        format!("{}s", secs)
    }
}

async fn ensure_persistent_ws_is_healthy(
    state: &mut PersistentWsState,
    verbose: bool,
) -> Result<PersistentWsHealth, String> {
    // Include ping readiness/flush and server-ping replies in the same budget.
    // Otherwise a background keepalive can hold the state mutex indefinitely.
    tokio::time::timeout(
        Duration::from_millis(WEBSOCKET_PERSISTENT_HEALTHCHECK_TIMEOUT_MS),
        persistent_ws_healthcheck(state, verbose),
    )
    .await
    .map_err(|_| {
        format!(
            "healthcheck timeout after {}ms",
            WEBSOCKET_PERSISTENT_HEALTHCHECK_TIMEOUT_MS
        )
    })?
}

async fn persistent_ws_healthcheck(
    state: &mut PersistentWsState,
    verbose: bool,
) -> Result<PersistentWsHealth, String> {
    let response_idle_for = state.last_response_completed_at.elapsed();
    if persistent_ws_idle_requires_reconnect(response_idle_for) {
        jcode_base::logging::info(&format!(
            "Persistent WS idle for {}s; reconnecting before reuse",
            response_idle_for.as_secs()
        ));
        return Ok(PersistentWsHealth::Reconnect {
            reset_reason: "idle_reconnect",
            detail: format!("response_idle_secs={}", response_idle_for.as_secs()),
        });
    }

    let idle_for = state.last_activity_at.elapsed();
    if !persistent_ws_idle_needs_healthcheck(idle_for) {
        return Ok(PersistentWsHealth::Healthy);
    }

    if verbose {
        jcode_base::logging::info(&format!(
            "Persistent WS idle for {}ms; sending healthcheck ping before reuse",
            idle_for.as_millis()
        ));
    }

    let ping_payload = next_persistent_ws_ping_payload();
    state
        .ws_stream
        .send(WsMessage::Ping(ping_payload.clone()))
        .await
        .map_err(|err| format!("healthcheck ping send error: {}", err))?;

    let started_at = Instant::now();
    let timeout = Duration::from_millis(WEBSOCKET_PERSISTENT_HEALTHCHECK_TIMEOUT_MS);

    while started_at.elapsed() < timeout {
        let remaining = timeout.saturating_sub(started_at.elapsed());
        let next_item = tokio::time::timeout(remaining, state.ws_stream.next())
            .await
            .map_err(|_| {
                format!(
                    "healthcheck pong timeout after {}ms",
                    WEBSOCKET_PERSISTENT_HEALTHCHECK_TIMEOUT_MS
                )
            })?;

        match next_item {
            Some(Ok(WsMessage::Pong(payload))) if payload == ping_payload => {
                state.last_activity_at = Instant::now();
                if verbose {
                    jcode_base::logging::info(&format!(
                        "Persistent WS healthcheck pong after {}ms",
                        started_at.elapsed().as_millis()
                    ));
                }
                return Ok(PersistentWsHealth::Healthy);
            }
            Some(Ok(WsMessage::Pong(_))) => {
                // A delayed pong from an earlier probe may be observed before
                // this probe's response. Only the payload-correlated pong proves
                // the socket is currently healthy.
                continue;
            }
            Some(Ok(WsMessage::Ping(payload))) => {
                state
                    .ws_stream
                    .send(WsMessage::Pong(payload))
                    .await
                    .map_err(|err| format!("healthcheck pong send error: {}", err))?;
                state.last_activity_at = Instant::now();
            }
            Some(Ok(WsMessage::Close(frame))) => {
                let detail = frame
                    .map(|frame| format!("close_code={} close_reason={}", frame.code, frame.reason))
                    .unwrap_or_else(|| "close_frame_without_status".to_string());
                return Ok(PersistentWsHealth::Reconnect {
                    reset_reason: "healthcheck_reconnect",
                    detail,
                });
            }
            Some(Ok(other)) => {
                return Err(format!(
                    "unexpected websocket frame during healthcheck: {:?}",
                    other
                ));
            }
            Some(Err(err)) => {
                return Err(format!("healthcheck receive error: {}", err));
            }
            None => {
                return Ok(PersistentWsHealth::Reconnect {
                    reset_reason: "healthcheck_reconnect",
                    detail: "websocket_stream_ended".to_string(),
                });
            }
        }
    }

    Ok(PersistentWsHealth::Reconnect {
        reset_reason: "healthcheck_reconnect",
        detail: format!(
            "healthcheck_ended_without_pong_after_{}ms",
            WEBSOCKET_PERSISTENT_HEALTHCHECK_TIMEOUT_MS
        ),
    })
}

fn spawn_persistent_ws_keepalive(
    persistent_ws: Weak<Mutex<Option<PersistentWsState>>>,
    reconnect: Arc<WsReconnectTracker>,
    connection_started_at: Instant,
    model: String,
) -> tokio::task::JoinHandle<()> {
    spawn_persistent_ws_keepalive_with_interval(
        persistent_ws,
        reconnect,
        connection_started_at,
        model,
        Duration::from_secs(WEBSOCKET_PERSISTENT_KEEPALIVE_INTERVAL_SECS),
    )
}

fn spawn_persistent_ws_keepalive_with_interval(
    persistent_ws: Weak<Mutex<Option<PersistentWsState>>>,
    reconnect: Arc<WsReconnectTracker>,
    connection_started_at: Instant,
    model: String,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    let generation = reconnect.generation.load(AtomicOrdering::Acquire);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;

            let Some(persistent_ws) = persistent_ws.upgrade() else {
                return;
            };
            let mut guard = persistent_ws.lock().await;
            let Some(mut state) = guard.take() else {
                return;
            };
            if state.connected_at != connection_started_at {
                *guard = Some(state);
                return;
            }

            if state.connected_at.elapsed()
                >= Duration::from_secs(WEBSOCKET_PERSISTENT_MAX_AGE_SECS)
            {
                log_openai_stream_lifecycle(
                    jcode_base::logging::LogLevel::Info,
                    "persistent_state_reset",
                    || {
                        vec![
                            ("model", model.clone()),
                            ("reason", "max_age".to_string()),
                            ("source", "background_keepalive".to_string()),
                        ]
                    },
                );
                *guard = None;
                return;
            }

            let response_idle_for = state.last_response_completed_at.elapsed();
            if persistent_ws_idle_requires_reconnect(response_idle_for) {
                jcode_base::logging::info(&format!(
                    "Persistent WS idle for {}s; stopping background keepalive",
                    response_idle_for.as_secs()
                ));
                log_openai_stream_lifecycle(
                    jcode_base::logging::LogLevel::Info,
                    "persistent_state_reset",
                    || {
                        vec![
                            ("model", model.clone()),
                            ("reason", "idle_reconnect".to_string()),
                            ("source", "background_keepalive".to_string()),
                        ]
                    },
                );
                *guard = None;
                return;
            }

            // The Responses endpoint can send its own WebSocket ping while the
            // conversation is idle. A send-only heartbeat does not poll the
            // stream, so it cannot answer that server ping and the connection
            // can still be closed. Run the same payload-correlated round trip
            // used before foreground reuse while holding the state mutex. This
            // keeps one reader at a time and gives server control frames a
            // bounded opportunity to be processed.
            match ensure_persistent_ws_is_healthy(&mut state, false).await {
                Ok(PersistentWsHealth::Healthy) => *guard = Some(state),
                Ok(PersistentWsHealth::Reconnect {
                    reset_reason,
                    detail,
                }) => {
                    reconnect.record(generation, &state);
                    jcode_base::logging::info(&format!(
                        "Persistent WS background keepalive requested reconnect: {}",
                        detail
                    ));
                    log_openai_stream_lifecycle(
                        jcode_base::logging::LogLevel::Info,
                        "persistent_state_reset",
                        || {
                            vec![
                                ("model", model.clone()),
                                ("reason", reset_reason.to_string()),
                                ("source", "background_keepalive".to_string()),
                                ("detail", detail),
                            ]
                        },
                    );
                    *guard = None;
                    return;
                }
                Err(error) => {
                    reconnect.record(generation, &state);
                    jcode_base::logging::warn(&format!(
                        "Persistent WS background keepalive failed: {}",
                        error
                    ));
                    log_openai_stream_lifecycle(
                        jcode_base::logging::LogLevel::Warn,
                        "persistent_state_reset",
                        || {
                            vec![
                                ("model", model.clone()),
                                ("reason", "healthcheck_failed".to_string()),
                                ("source", "background_keepalive".to_string()),
                                ("error", error),
                            ]
                        },
                    );
                    *guard = None;
                    return;
                }
            }
        }
    })
}

pub struct OpenAIProvider {
    client: Client,
    credentials: Arc<RwLock<CodexCredentials>>,
    credential_mode: Arc<RwLock<OpenAICredentialMode>>,
    oauth_account: StdRwLock<Option<String>>,
    model: Arc<RwLock<String>>,
    prompt_cache_key: Option<String>,
    cache_session_id: StdRwLock<String>,
    turn_id: StdRwLock<Option<String>>,
    turn_state: Arc<StdMutex<Option<String>>>,
    prompt_cache_retention: Option<String>,
    max_output_tokens: Option<u32>,
    reasoning_effort: Arc<StdRwLock<Option<String>>>,
    model_reasoning_efforts: Arc<StdRwLock<HashMap<String, Vec<String>>>>,
    model_service_tiers: Arc<StdRwLock<HashMap<String, Vec<String>>>>,
    service_tier: Arc<StdRwLock<Option<String>>>,
    premium_speed: StdRwLock<Option<speed::PremiumSpeed>>,
    native_compaction_mode: OpenAINativeCompactionMode,
    native_compaction_threshold_tokens: usize,
    transport_mode: Arc<RwLock<OpenAITransportMode>>,
    websocket_cooldowns: Arc<RwLock<HashMap<String, Instant>>>,
    websocket_failure_streaks: Arc<RwLock<HashMap<String, u32>>>,
    /// Persistent WebSocket connection for incremental continuation
    persistent_ws: Arc<Mutex<Option<PersistentWsState>>>,
    ws_reconnect: Arc<WsReconnectTracker>,
    canonical_input_cache: jcode_provider_core::fingerprint::ResponsesFingerprintCache,
    /// Cache-preserving reasoning-effort updates for the active Responses
    /// chain. Never written into the stored transcript.
    responses_effort_timeline: StdMutex<responses_effort::ResponsesEffortTimeline>,
    prewarm: Arc<openai_websocket_prewarm::PrewarmSlot>,
    /// Browser-backed ChatGPT state for web-only models such as GPT-5.6 Pro.
    chatgpt_web: Arc<chatgpt_web::ChatGptWebState>,
    /// True when this runtime was created without API credentials. It can still
    /// serve browser-backed models and upgrades in place after a successful login.
    browser_only: Arc<AtomicBool>,
    continuation_reset_pending: AtomicBool,
}

impl OpenAIProvider {
    fn new_cache_session_id() -> String {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        format!(
            "jcode-{}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_micros(),
            NEXT_ID.fetch_add(1, AtomicOrdering::Relaxed)
        )
    }

    fn cache_routing_key(&self) -> String {
        self.prompt_cache_key.clone().unwrap_or_else(|| {
            self.cache_session_id
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        })
    }

    /// A new cache domain cannot inherit the previous chain's top-level effort.
    fn reset_responses_effort_timeline(&self, reason: &str) {
        let mut timeline = self
            .responses_effort_timeline
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *timeline = Default::default();
        jcode_base::logging::debug(&format!("Reset OpenAI Responses effort timeline: {reason}"));
    }

    fn effective_prompt_cache_retention<'a>(
        model_id: &str,
        configured: Option<&'a str>,
    ) -> Option<&'a str> {
        jcode_base::provider::openai::effective_prompt_cache_retention(model_id, configured)
    }

    pub fn new(credentials: CodexCredentials) -> Self {
        Self::new_inner(credentials, false)
    }

    /// Construct the OpenAI runtime for browser-backed models when no Codex or
    /// platform API credential exists. API models remain unavailable until a
    /// later auth refresh successfully loads credentials.
    pub fn new_browser_only() -> Self {
        Self::new_inner(
            CodexCredentials {
                access_token: String::new(),
                refresh_token: String::new(),
                id_token: None,
                account_id: None,
                expires_at: None,
            },
            true,
        )
    }

    fn new_inner(credentials: CodexCredentials, browser_only: bool) -> Self {
        let credential_mode = if browser_only {
            OpenAICredentialMode::Auto
        } else {
            OpenAICredentialMode::from_runtime_env(jcode_provider_core::DualAuthProvider::OpenAI)
        };
        let credentials = if browser_only {
            credentials
        } else {
            match credential_mode {
                OpenAICredentialMode::Auto => credentials,
                OpenAICredentialMode::OAuth | OpenAICredentialMode::ApiKey => {
                    load_credentials_for_mode(credential_mode).unwrap_or(credentials)
                }
            }
        };

        // Check for model override from environment
        let catalog_scope = Self::catalog_scope_for(&credentials);
        let mut model = if browser_only {
            CHATGPT_WEB_MODEL.to_string()
        } else {
            jcode_env::var("JCODE_OPENAI_MODEL")
                .unwrap_or_else(|_| {
                    jcode_base::provider::get_best_available_openai_model_for_scope(&catalog_scope)
                        .unwrap_or_else(|| DEFAULT_MODEL.to_string())
                })
                .trim()
                .to_string()
        };
        if !is_chatgpt_web_model(&model)
            && !jcode_base::provider::known_openai_model_ids_for_scope(&catalog_scope)
                .iter()
                .any(|known| known == &model)
        {
            jcode_base::logging::info(&format!(
                "Warning: '{}' is not supported; falling back to '{}'",
                model, DEFAULT_MODEL
            ));
            model = DEFAULT_MODEL.to_string();
        }

        let prompt_cache_key = jcode_env::var("JCODE_OPENAI_PROMPT_CACHE_KEY")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let prompt_cache_retention =
            jcode_base::provider::openai::prompt_cache_retention_from_env();
        if prompt_cache_retention.is_none()
            && let Ok(raw) = jcode_env::var("JCODE_OPENAI_PROMPT_CACHE_RETENTION")
            && !raw.trim().is_empty()
        {
            jcode_base::logging::warn(&format!(
                "Unsupported JCODE_OPENAI_PROMPT_CACHE_RETENTION '{}'; expected 'in_memory' or '24h'",
                raw.trim()
            ));
        }
        let max_output_tokens = Self::load_max_output_tokens();
        let reasoning_effort = jcode_base::config::config()
            .provider
            .openai_reasoning_effort
            .as_deref()
            .and_then(Self::normalize_reasoning_effort);
        let transport_mode = OpenAITransportMode::from_config(
            jcode_base::config::config()
                .provider
                .openai_transport
                .as_deref(),
        );
        let native_compaction_mode = OpenAINativeCompactionMode::from_config(
            &jcode_base::config::config()
                .provider
                .openai_native_compaction_mode,
        );
        let native_compaction_threshold_tokens = jcode_base::config::config()
            .provider
            .openai_native_compaction_threshold_tokens
            .max(1000);
        let model_reasoning_efforts =
            jcode_base::provider::cached_openai_reasoning_efforts_for_scope(&catalog_scope)
                .unwrap_or_default();

        let provider = Self {
            client: jcode_provider_core::shared_http_client(),
            credentials: Arc::new(RwLock::new(credentials)),
            credential_mode: Arc::new(RwLock::new(credential_mode)),
            oauth_account: StdRwLock::new(None),
            model: Arc::new(RwLock::new(model)),
            prompt_cache_key,
            cache_session_id: StdRwLock::new(Self::new_cache_session_id()),
            turn_id: StdRwLock::new(None),
            turn_state: Arc::new(StdMutex::new(None)),
            prompt_cache_retention,
            max_output_tokens,
            reasoning_effort: Arc::new(StdRwLock::new(reasoning_effort)),
            model_reasoning_efforts: Arc::new(StdRwLock::new(model_reasoning_efforts)),
            model_service_tiers: Arc::new(StdRwLock::new(
                jcode_base::provider::cached_openai_service_tiers_for_scope(&catalog_scope)
                    .unwrap_or_default(),
            )),
            service_tier: Arc::new(StdRwLock::new(None)),
            premium_speed: StdRwLock::new(None),
            native_compaction_mode,
            native_compaction_threshold_tokens,
            transport_mode: Arc::new(RwLock::new(transport_mode)),
            websocket_cooldowns: Arc::clone(&WEBSOCKET_COOLDOWNS),
            websocket_failure_streaks: Arc::clone(&WEBSOCKET_FAILURE_STREAKS),
            persistent_ws: registered_persistent_ws(),
            ws_reconnect: Arc::new(WsReconnectTracker::default()),
            canonical_input_cache: Default::default(),
            responses_effort_timeline: StdMutex::new(Default::default()),
            prewarm: Arc::new(openai_websocket_prewarm::PrewarmSlot::default()),
            chatgpt_web: Arc::new(chatgpt_web::ChatGptWebState::new()),
            browser_only: Arc::new(AtomicBool::new(browser_only)),
            continuation_reset_pending: AtomicBool::new(false),
        };
        provider.revalidate_reasoning_effort();
        provider.warn_unsupported_service_tier();
        provider
    }

    fn is_browser_only(&self) -> bool {
        self.browser_only.load(AtomicOrdering::Acquire)
    }

    fn load_selected_credentials(&self, mode: OpenAICredentialMode) -> Result<CodexCredentials> {
        match (mode, self.oauth_account_label()) {
            (OpenAICredentialMode::Auto | OpenAICredentialMode::OAuth, Some(label)) => {
                jcode_base::auth::codex::load_credentials_for_account(&label)
            }
            _ => load_credentials_for_mode(mode),
        }
    }

    fn refresh_account_label(&self) -> Option<String> {
        self.oauth_account_label()
            .or_else(jcode_base::auth::codex::active_account_label)
    }

    pub(crate) fn reload_credentials_now(&self) {
        let mode = self
            .credential_mode
            .try_read()
            .map(|mode| *mode)
            .unwrap_or(OpenAICredentialMode::Auto);
        if let Ok(credentials) = self.load_selected_credentials(mode) {
            match self.credentials.try_write() {
                Ok(mut guard) => {
                    *guard = credentials;
                    self.browser_only.store(false, AtomicOrdering::Release);
                    drop(guard);
                    self.reload_cached_reasoning_efforts();
                }
                Err(_) => {
                    jcode_base::logging::info(
                        "OpenAI credentials were updated on disk, but the in-memory credential lock was busy; async refresh will retry",
                    );
                }
            }
        }

        self.clear_persistent_ws_try("credentials reloaded");
    }

    pub(crate) fn set_credential_mode(&self, mode: OpenAICredentialMode) -> Result<()> {
        self.set_credential_mode_inner(mode, true)
    }

    fn set_credential_mode_inner(
        &self,
        mode: OpenAICredentialMode,
        publish_identity: bool,
    ) -> Result<()> {
        let credentials = self.load_selected_credentials(mode)?;
        match self.credentials.try_write() {
            Ok(mut guard) => {
                *guard = credentials;
                self.browser_only.store(false, AtomicOrdering::Release);
                drop(guard);
                self.reload_cached_reasoning_efforts();
            }
            Err(_) => {
                anyhow::bail!(
                    "Cannot change OpenAI credential mode while a request is in progress"
                );
            }
        }
        match self.credential_mode.try_write() {
            Ok(mut guard) => {
                *guard = mode;
            }
            Err(_) => {
                anyhow::bail!(
                    "Cannot change OpenAI credential mode while a request is in progress"
                );
            }
        }
        // Keep the runtime provider identity in sync with the explicit credential
        // choice so UI surfaces report the auth method requests will actually use.
        // `Auto` leaves the existing identity untouched.
        if publish_identity {
            if let Some(route) = mode.auth_route(jcode_provider_core::DualAuthProvider::OpenAI) {
                jcode_base::env::set_var("JCODE_RUNTIME_PROVIDER", route.runtime_provider_key());
            }
            jcode_base::auth::AuthStatus::invalidate_cached_status();
        }
        Ok(())
    }

    fn reload_cached_reasoning_efforts(&self) {
        let tiers =
            jcode_base::provider::cached_openai_service_tiers_for_scope(&self.catalog_scope())
                .unwrap_or_default();
        *self
            .model_service_tiers
            .write()
            .unwrap_or_else(|p| p.into_inner()) = tiers;
        self.warn_unsupported_service_tier();
        let cached =
            jcode_base::provider::cached_openai_reasoning_efforts_for_scope(&self.catalog_scope())
                .unwrap_or_default();
        match self.model_reasoning_efforts.write() {
            Ok(mut efforts) => *efforts = cached,
            Err(poisoned) => *poisoned.into_inner() = cached,
        }
        self.revalidate_reasoning_effort();
    }

    fn supports_service_tier(&self, model: &str, tier: &str) -> bool {
        if tier == "flex" {
            return true;
        }
        let model = jcode_provider_core::model_id::canonical(model);
        let tiers = self
            .model_service_tiers
            .read()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(advertised) = tiers
            .get(&model)
            .or_else(|| tiers.get(jcode_provider_core::model_id::slash_base(&model)))
        {
            return advertised.iter().any(|id| id == tier);
        }
        tier != "ultrafast"
            || jcode_provider_core::service_tier::openai_model_supports_ultrafast(&model)
    }

    fn effective_service_tier(&self, model: &str) -> Option<String> {
        self.service_tier
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .filter(|tier| self.supports_service_tier(model, tier))
    }

    fn warn_unsupported_service_tier(&self) {
        let model = self.model();
        let stored = self
            .service_tier
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(tier) = stored.filter(|tier| !self.supports_service_tier(&model, tier)) {
            jcode_base::logging::warn(&format!(
                "OpenAI model '{model}' does not advertise configured service tier '{tier}'; omitting it from requests (configuration unchanged)"
            ));
        }
    }

    pub(crate) fn credential_mode_snapshot(&self) -> OpenAICredentialMode {
        self.credential_mode
            .try_read()
            .map(|mode| *mode)
            .unwrap_or(OpenAICredentialMode::Auto)
    }

    async fn clear_persistent_ws(&self, reason: &str) {
        self.prewarm.clear();
        let mut persistent_ws = self.persistent_ws.lock().await;
        if persistent_ws.is_some() {
            jcode_base::logging::info(&format!("Clearing persistent OpenAI WS state: {}", reason));
        }
        *persistent_ws = None;
    }

    fn is_chatgpt_mode(credentials: &CodexCredentials) -> bool {
        !credentials.refresh_token.is_empty() || credentials.id_token.is_some()
    }

    /// The egress label of the credential in use: an OAuth login by its
    /// account label, a platform API key by the bare provider entry.
    fn egress_label<'a>(
        credentials: &CodexCredentials,
        account_label: Option<&'a str>,
    ) -> Option<&'a str> {
        account_label.filter(|_| Self::is_chatgpt_mode(credentials))
    }

    /// Model-catalog scope for the credential this runtime will actually send.
    /// ChatGPT/Codex OAuth and platform API keys expose different model lists,
    /// so validation, availability, and refresh must all use the loaded
    /// credential's own catalog instead of one shared per-account slot.
    pub(crate) fn catalog_scope_for(credentials: &CodexCredentials) -> String {
        if Self::is_chatgpt_mode(credentials)
            && let Ok(accounts) = jcode_base::auth::codex::list_accounts()
            && let Some(label) =
                jcode_base::auth::codex::account_label_for_credentials(&accounts, credentials)
        {
            return label;
        }
        // Unmatched legacy OAuth credentials retain the existing account fallback.
        jcode_base::provider::openai_catalog_scope_for_credential(
            Self::is_chatgpt_mode(credentials),
            &credentials.access_token,
        )
    }

    fn selected_catalog_scope_for(&self, credentials: &CodexCredentials) -> String {
        if Self::is_chatgpt_mode(credentials)
            && let Some(label) = self.oauth_account_label()
        {
            label
        } else {
            Self::catalog_scope_for(credentials)
        }
    }

    pub(crate) fn catalog_scope(&self) -> String {
        match self.credentials.try_read() {
            Ok(credentials) => self.selected_catalog_scope_for(&credentials),
            // Writers hold this lock only briefly (token refresh / mode swap).
            // Fall back to the account scope rather than blocking.
            Err(_) => self.oauth_account_label().unwrap_or_else(|| {
                jcode_base::provider::openai_catalog_scope_for_credential(true, "")
            }),
        }
    }

    async fn catalog_scope_async(&self) -> String {
        self.selected_catalog_scope_for(&*self.credentials.read().await)
    }

    fn catalog_credential_identity(credentials: &CodexCredentials) -> String {
        credentials
            .account_id
            .as_ref()
            .filter(|value| !value.is_empty())
            .or_else(|| {
                (!credentials.refresh_token.is_empty()).then_some(&credentials.refresh_token)
            })
            .unwrap_or(&credentials.access_token)
            .clone()
    }

    fn should_prefer_websocket(model: &str) -> bool {
        !model.trim().is_empty()
    }

    fn normalize_reasoning_effort(raw: &str) -> Option<String> {
        let value = raw.trim().to_lowercase();
        if value.is_empty() {
            return None;
        }
        match value.as_str() {
            // `swarm` is a UI sentinel meaning "configured root effort + use the swarm tool".
            // We keep it stored so the UI/session reflect it and the agent appends
            // the swarm reminder to user messages; it is translated to a real
            // effort at request time by `api_reasoning_effort`.
            "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "persistent"
            | "swarm" => Some(value),
            other => {
                jcode_base::logging::info(&format!(
                    "Warning: Ignoring unsupported OpenAI reasoning effort '{}'; expected none|minimal|low|medium|high|xhigh|max|persistent|swarm.",
                    other
                ));
                None
            }
        }
    }

    fn efforts_for_model(&self, model: &str) -> Vec<&'static str> {
        let model = jcode_provider_core::model_id::canonical(model);
        // Platform-API-only GPT Pro models never appear in the Codex catalog,
        // so their ladders are pinned from live Responses API behavior:
        // gpt-5-pro accepts only `high`; newer pro generations accept
        // medium/high/xhigh.
        if jcode_provider_core::is_openai_api_only_pro_model(&model) {
            return if model.starts_with("gpt-5-pro") {
                vec!["high", "swarm"]
            } else {
                vec!["medium", "high", "xhigh", "swarm"]
            };
        }
        let advertised = self
            .model_reasoning_efforts
            .read()
            .map(|efforts| efforts.get(&model).cloned())
            .unwrap_or_else(|poisoned| poisoned.into_inner().get(&model).cloned());
        jcode_provider_core::reasoning::openai_model_efforts(&model, advertised.as_deref())
    }

    // Resolve defaults on use, never storing them as user choices across model changes.
    fn effective_effort_for_model(&self, model: &str) -> Option<String> {
        let selected = self
            .reasoning_effort
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        selected.or_else(|| {
            jcode_provider_core::reasoning::preferred_openai_effort(&self.efforts_for_model(model))
                .map(str::to_owned)
        })
    }

    fn revalidate_reasoning_effort(&self) {
        let current = self
            .reasoning_effort
            .read()
            .map(|effort| effort.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
        let Some(current) = current else {
            return;
        };
        if jcode_base::prompt::is_swarm_effort(&current)
            || self.available_efforts().contains(&current.as_str())
        {
            return;
        }
        jcode_base::logging::info(&format!(
            "Clearing OpenAI reasoning effort '{}' because model '{}' does not advertise it",
            current,
            self.model()
        ));
        match self.reasoning_effort.write() {
            Ok(mut effort) => *effort = None,
            Err(poisoned) => *poisoned.into_inner() = None,
        }
    }

    /// Resolve swarm effort only at the wire boundary, preserving the stored mode.
    fn api_reasoning_effort(&self, effort: Option<&str>) -> Option<String> {
        self.api_reasoning_effort_with_swarm_root(
            effort,
            effort.and_then(jcode_base::prompt::swarm_root_reasoning_effort),
        )
    }

    fn api_reasoning_effort_with_swarm_root(
        &self,
        effort: Option<&str>,
        swarm_root: Option<&str>,
    ) -> Option<String> {
        let effort = effort?;
        if !jcode_base::prompt::is_swarm_effort(effort) {
            return Some(effort.to_string());
        }
        let resolved = swarm_root.unwrap_or("max");
        let available = self.available_efforts();
        let ladder = jcode_provider_core::OPENAI_SELECTABLE_EFFORTS;
        let requested = ladder.iter().position(|e| *e == resolved)?;
        // Preserve the old strongest-advertised mapping for max. For lower
        // configured levels prefer the closest supported level at or below it,
        // falling back to the minimum on models with a restricted ladder.
        ladder[..=requested]
            .iter()
            .rev()
            .find(|candidate| available.contains(candidate))
            .or_else(|| {
                ladder.iter().find(|candidate| {
                    !jcode_base::prompt::is_swarm_effort(candidate) && available.contains(candidate)
                })
            })
            .map(|effort| (*effort).to_string())
    }

    fn context_window_for_model(&self, model: &str) -> usize {
        jcode_provider_core::context_limit_for_model_with_provider(model, Some(self.name()))
            .unwrap_or(jcode_provider_core::DEFAULT_CONTEXT_LIMIT)
    }

    fn native_compaction_threshold_for_model(&self, model: &str) -> Option<usize> {
        if self.native_compaction_mode != OpenAINativeCompactionMode::Auto
            || is_chatgpt_web_model(model)
        {
            return None;
        }
        let window = self.context_window_for_model(model);
        let config = jcode_base::config::config();
        let policy = config.compaction.resolve(Some(self.name()), Some(model));
        // Only one compactor may own a response. A server-side threshold can
        // fire in the response stream before the local SnapCompact scheduler.
        if policy.snapcompact {
            return None;
        }
        let threshold = match policy.reactive_threshold_tokens {
            Some(tokens) => {
                jcode_base::compaction::absolute_threshold_for_window(&policy, window, tokens)?
            }
            None => self.native_compaction_threshold_tokens,
        };
        Some(threshold.max(1000).min(window.max(1000)))
    }

    fn parse_max_output_tokens(raw: Option<&str>) -> Option<u32> {
        let raw = match raw {
            Some(value) => value.trim(),
            None => return Some(DEFAULT_MAX_OUTPUT_TOKENS),
        };
        if raw.is_empty() {
            return Some(DEFAULT_MAX_OUTPUT_TOKENS);
        }
        match raw.parse::<u32>() {
            Ok(0) => None,
            Ok(value) => Some(value),
            Err(_) => {
                jcode_base::logging::warn(&format!(
                    "Invalid JCODE_OPENAI_MAX_OUTPUT_TOKENS='{}'; using default {}",
                    raw, DEFAULT_MAX_OUTPUT_TOKENS
                ));
                Some(DEFAULT_MAX_OUTPUT_TOKENS)
            }
        }
    }

    fn normalize_service_tier(raw: &str) -> Result<Option<String>> {
        let value = raw.trim().to_ascii_lowercase();
        if value.is_empty() {
            return Ok(None);
        }

        match value.as_str() {
            "fast" | "priority" => Ok(Some("priority".to_string())),
            "ultrafast" | "ultra" | "ultra-fast" => Ok(Some("ultrafast".to_string())),
            "flex" => Ok(Some("flex".to_string())),
            "default" | "auto" | "none" | "off" | "standard" => Ok(None),
            other => anyhow::bail!(
                "Unsupported OpenAI service tier '{}'; expected priority|fast|ultrafast|flex|standard|default|off",
                other
            ),
        }
    }

    fn load_max_output_tokens() -> Option<u32> {
        let raw = jcode_env::var("JCODE_OPENAI_MAX_OUTPUT_TOKENS").ok();
        let parsed = Self::parse_max_output_tokens(raw.as_deref());
        if raw.is_some() {
            match parsed {
                Some(value) => jcode_base::logging::info(&format!(
                    "OpenAI max_output_tokens configured to {}",
                    value
                )),
                None => jcode_base::logging::info(
                    "OpenAI max_output_tokens disabled (JCODE_OPENAI_MAX_OUTPUT_TOKENS=0)",
                ),
            }
        }
        parsed
    }

    fn responses_url(credentials: &CodexCredentials) -> String {
        #[cfg(any(test, feature = "loopback-fixture"))]
        if Self::is_chatgpt_mode(credentials)
            && (cfg!(test) || jcode_env::var("JCODE_TEST_SESSION").as_deref() == Ok("1"))
            && let Ok(base) = jcode_env::var("JCODE_TEST_OPENAI_OAUTH_BASE")
            && let Ok(url) = reqwest::Url::parse(&base)
            && url.scheme() == "http"
            && url.host_str() == Some("127.0.0.1")
            && url.port().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
        {
            return format!("{}/{RESPONSES_PATH}", base.trim_end_matches('/'));
        }
        #[cfg(feature = "loopback-fixture")]
        if Self::is_chatgpt_mode(credentials) {
            // A fixture daemon must fail closed, never contact the live service.
            return format!("http://127.0.0.1:1/{RESPONSES_PATH}");
        }
        let base = if Self::is_chatgpt_mode(credentials) {
            // ChatGPT/Codex OAuth backend is fixed; a custom base only applies
            // to API-key usage of the native Responses API.
            CHATGPT_API_BASE.to_string()
        } else {
            Self::resolve_api_base()
        };
        format!("{}/{}", base.trim_end_matches('/'), RESPONSES_PATH)
    }

    /// Resolve the OpenAI Responses API base URL for **API-key** mode.
    ///
    /// Defaults to `https://api.openai.com/v1`, but honors a user override so
    /// the native `openai-api` provider can target a local/proxied Responses
    /// API endpoint (issue #343). Checked in order:
    /// `JCODE_OPENAI_API_BASE`, `OPENAI_BASE_URL`, `OPENAI_API_BASE`.
    ///
    /// The override must be an absolute `http(s)://` URL; anything else is
    /// logged and ignored so a malformed value never silently breaks requests.
    /// A `/responses` suffix is not expected here (it is appended by callers),
    /// so a trailing `/responses` is trimmed to avoid `.../responses/responses`.
    pub(crate) fn resolve_api_base() -> String {
        jcode_base::provider::openai::resolve_api_base()
    }

    fn responses_ws_url(credentials: &CodexCredentials) -> String {
        let base = Self::responses_url(credentials);
        base.replace("https://", "wss://")
            .replace("http://", "ws://")
    }

    fn responses_compact_url(credentials: &CodexCredentials) -> String {
        format!("{}/compact", Self::responses_url(credentials))
    }

    async fn authenticated_account(&self) -> Result<(Option<String>, String)> {
        let account = self.refresh_account_label();
        let token = openai_access_token(account.clone(), &self.credentials).await?;
        Ok((account, token))
    }

    async fn model_id(&self) -> String {
        let current = self.model.read().await.clone();
        if jcode_provider_core::worker_request_is_pinned()
            || self.requested_premium_speed().is_some()
        {
            return current.strip_suffix("[1m]").unwrap_or(&current).to_string();
        }
        let scope = self.catalog_scope_async().await;
        let availability = jcode_base::provider::model_availability_for_scope(&scope, &current);

        match availability.state {
            jcode_base::provider::AccountModelAvailabilityState::Unavailable => {
                if let Some(detail) = availability.reason {
                    jcode_base::logging::info(&format!(
                        "Model '{}' currently unavailable ({}); selecting fallback",
                        current, detail
                    ));
                }
                if let Some(fallback) =
                    jcode_base::provider::get_best_available_openai_model_for_scope(&scope)
                    && fallback != current
                {
                    jcode_base::logging::info(&format!(
                        "Model '{}' not available for account; falling back to '{}'",
                        current, fallback
                    ));
                    {
                        let mut w = self.model.write().await;
                        *w = fallback.clone();
                    }
                    self.clear_persistent_ws(
                        "automatic OpenAI model fallback changed the response chain",
                    )
                    .await;
                    return fallback;
                }
            }
            jcode_base::provider::AccountModelAvailabilityState::Unknown => {
                if jcode_base::provider::should_refresh_openai_model_catalog_for_scope(&scope)
                    && jcode_base::provider::begin_openai_model_catalog_refresh_for_scope(&scope)
                {
                    let is_chatgpt_mode = {
                        let creds = self.credentials.read().await;
                        Self::is_chatgpt_mode(&creds)
                    };
                    // Go through the expiry-aware helper so a token that is
                    // about to (or already did) expire gets refreshed before
                    // the catalog request instead of guaranteeing a 401. Fall
                    // back to the raw snapshot if refresh fails; the fetch
                    // will then fail and finish the in-flight marker.
                    let token =
                        match openai_access_token(self.refresh_account_label(), &self.credentials)
                            .await
                        {
                            Ok(token) => token,
                            Err(_) if self.oauth_account_label().is_some() => String::new(),
                            Err(_) => self.credentials.read().await.access_token.clone(),
                        };
                    jcode_base::provider::refresh_openai_model_catalog_in_background_for_scope(
                        token,
                        self.refresh_account_label(),
                        is_chatgpt_mode,
                        "openai-request-setup",
                        scope.clone(),
                    );
                }
            }
            jcode_base::provider::AccountModelAvailabilityState::Available => {}
        }

        current.strip_suffix("[1m]").unwrap_or(&current).to_string()
    }

    fn diagnostic_persistent_ws_summary(&self) -> String {
        match self.persistent_ws.try_lock() {
            Ok(guard) => guard
                .as_ref()
                .map(|state| state.diag_snapshot().log_fields())
                .unwrap_or_else(|| PersistentWsDiagSnapshot::absent().log_fields()),
            Err(_) => "persistent_ws=busy".to_string(),
        }
    }

    pub fn diagnostic_state_summary(&self) -> String {
        let transport_mode = self
            .transport_mode
            .try_read()
            .map(|mode| mode.as_str().to_string())
            .unwrap_or_else(|_| "busy".to_string());
        format!(
            "transport_mode={} websocket_protocol=v2 {}",
            transport_mode,
            self.diagnostic_persistent_ws_summary()
        )
    }
}

#[path = "openai/stream.rs"]
mod stream;

#[cfg(test)]
use self::openai_stream_runtime::is_retryable_error;
use self::openai_stream_runtime::{
    PersistentWsResult, is_retryable_error_with_hint, openai_access_token,
};
#[cfg(test)]
use self::stream::handle_openai_output_item;
use self::stream::{OpenAIResponsesStream, parse_openai_response_event};

mod chatgpt_web;
mod native_web_search;
mod openai_prewarm_request;
#[path = "openai_provider_impl.rs"]
mod openai_provider_impl;
#[path = "openai_stream_runtime.rs"]
mod openai_stream_runtime;
mod openai_websocket_prewarm;

#[path = "openai/websocket_health.rs"]
mod websocket_health;

use self::websocket_health::{
    WEBSOCKET_FALLBACK_NOTICE, WEBSOCKET_FIRST_EVENT_TIMEOUT_SECS,
    classify_websocket_fallback_reason, is_stream_activity_event, record_websocket_fallback,
    record_websocket_success, summarize_websocket_fallback_reason, websocket_activity_timeout_kind,
    websocket_cooldown_remaining, websocket_next_activity_timeout_secs_with_completion,
};
#[cfg(test)]
use self::websocket_health::{
    WEBSOCKET_MODEL_COOLDOWN_BASE_SECS, WEBSOCKET_MODEL_COOLDOWN_MAX_SECS, WebsocketFallbackReason,
    clear_websocket_cooldown, is_websocket_activity_payload, is_websocket_first_activity_payload,
    normalize_transport_model, set_websocket_cooldown, websocket_cooldown_for_streak,
    websocket_next_activity_timeout_secs, websocket_remaining_timeout_secs,
};

#[cfg(test)]
#[path = "openai_owned_request_tests.rs"]
mod owned_request_tests;

#[cfg(test)]
#[path = "openai_tests.rs"]
mod tests;

#[cfg(test)]
mod account_binding_tests;

mod tenant;
pub use tenant::TenantOpenAIProvider;

#[cfg(test)]
mod tenant_native_tests;
