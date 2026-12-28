//! Cursor provider runtime (direct ChatService HTTP/2 streaming), moved out
//! of `jcode-base` so provider edits compile only this crate plus a binary
//! relink instead of rebuilding the base -> app-core -> tui spine. The
//! binary's composition root registers [`CursorCliProvider`] with
//! `jcode_base::provider::external` at startup.
//!
//! The pure model-catalog data (`AVAILABLE_MODELS`, `is_known_model`) stays in
//! `jcode_base::provider_catalog::cursor` because base's model-routing logic needs it
//! without a runtime.
//!
//! Response model attribution is currently unavailable: the decoded ChatService
//! and AgentService response schemas do not expose a verified served-model
//! field. Catalog IDs and AgentService's locally resolved request model are
//! request metadata, not evidence of which model answered. Do not emit
//! `StreamEvent::ResolvedModel` from those values. Unknown protobuf fields must
//! not be guessed to contain model identity.
#![deny(unsafe_code)]

use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::Utc;
use jcode_base::auth::cursor as cursor_auth;
use jcode_base::provider_catalog::cursor::{AVAILABLE_MODELS, DEFAULT_MODEL};
use jcode_message_types::{ContentBlock, Message, Role, StreamEvent, ToolDefinition};
use jcode_provider_core::{EventStream, NativeToolResult, NativeToolResultSender, Provider};
use serde::Deserialize;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

mod agent_transport;
pub mod wire;

const MODELS_API_URL: &str = "https://api.cursor.com/v0/models";
const MAX_AGENT_MODELS_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PROMPT_CHARS: usize = 120_000;

fn canonical_input_payload(model: &str, system: &str, prompt: &str) -> Value {
    json!({
        "model": model,
        "system": (!system.trim().is_empty()).then_some(system),
        "prompt": prompt,
    })
}

/// Images sent to Cursor per request. Every turn is a fresh Cursor
/// conversation carrying the whole flattened history, so only the newest
/// images travel as bytes and older ones stay as text markers.
const MAX_ATTACHED_IMAGES: usize = 8;

/// An image for `UserMessage.selected_context.selected_images`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CursorImage {
    pub(crate) mime_type: String,
    pub(crate) data: Vec<u8>,
}

/// The flattened conversation text plus the image bytes its markers refer to.
pub(crate) struct CursorPrompt {
    pub(crate) text: String,
    pub(crate) images: Vec<CursorImage>,
}

fn is_attachable_mime(media_type: &str) -> bool {
    // Cursor's agent accepts only these formats.
    matches!(
        media_type,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

fn decode_attachable_image(media_type: &str, data: &str) -> Option<CursorImage> {
    use base64::Engine as _;
    if !is_attachable_mime(media_type) {
        return None;
    }
    let data = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .ok()?;
    Some(CursorImage {
        mime_type: media_type.to_string(),
        data,
    })
}

fn build_cli_prompt(system: &str, messages: &[Message]) -> CursorPrompt {
    let total_images = messages
        .iter()
        .flat_map(|message| &message.content)
        .filter(|block| {
            matches!(block, ContentBlock::Image { media_type, .. } if is_attachable_mime(media_type))
        })
        .count();
    let first_attached = total_images.saturating_sub(MAX_ATTACHED_IMAGES);
    let mut image_index = 0usize;
    let mut images = Vec::new();
    let mut out = String::new();

    if !system.trim().is_empty() {
        out.push_str("System:\n");
        out.push_str(system.trim());
        out.push_str("\n\n");
    }

    out.push_str("Conversation:\n");

    for message in messages {
        let role = match message.role {
            Role::User => "User",
            Role::Assistant => "Assistant",
        };
        out.push_str(role);
        out.push_str(":\n");

        for block in &message.content {
            match block {
                ContentBlock::Text { text, .. } => {
                    out.push_str(text);
                    out.push('\n');
                }
                ContentBlock::Reasoning { .. }
                | ContentBlock::ReasoningTrace { .. }
                | ContentBlock::AnthropicThinking { .. }
                | ContentBlock::OpenAIReasoning { .. } => {}
                ContentBlock::ToolUse { name, input, .. } => {
                    out.push_str("[tool_use ");
                    out.push_str(name);
                    out.push_str(" input=");
                    out.push_str(&input.to_string());
                    out.push_str("]\n");
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    out.push_str("[tool_result ");
                    out.push_str(tool_use_id);
                    out.push_str(" is_error=");
                    out.push_str(if is_error.unwrap_or(false) {
                        "true"
                    } else {
                        "false"
                    });
                    out.push_str("]\n");
                    out.push_str(content);
                    out.push('\n');
                }
                ContentBlock::Image { media_type, data } => {
                    let candidate = is_attachable_mime(media_type);
                    let attached = (candidate && image_index >= first_attached)
                        .then(|| decode_attachable_image(media_type, data))
                        .flatten();
                    if candidate {
                        image_index += 1;
                    }
                    match attached {
                        Some(image) => {
                            images.push(image);
                            out.push_str(&format!(
                                "[image {}: attached to this request]\n",
                                images.len()
                            ));
                        }
                        None if candidate && image_index <= first_attached => {
                            out.push_str(&format!(
                            "[image not attached: only the newest {MAX_ATTACHED_IMAGES} images are sent]\n"
                        ))
                        }
                        None => out.push_str(&format!(
                            "[image not attached: unsupported or unreadable {media_type}]\n"
                        )),
                    }
                }
                ContentBlock::Video { .. } => {
                    out.push_str("[video]\n");
                }
                ContentBlock::OpenAICompaction { .. } => {
                    out.push_str("[openai native compaction]\n");
                }
                ContentBlock::ToolReference { .. }
                | ContentBlock::ProviderNative { .. }
                | ContentBlock::Unknown => {}
            }
        }
        out.push('\n');
    }

    out.push_str("Assistant:\n");

    if out.chars().count() <= MAX_PROMPT_CHARS {
        return CursorPrompt { text: out, images };
    }

    let mut kept = out.chars().rev().take(MAX_PROMPT_CHARS).collect::<Vec<_>>();
    kept.reverse();
    let tail: String = kept.into_iter().collect();
    CursorPrompt {
        text: format!(
            "[Earlier conversation truncated to fit prompt limits]\n\n{}",
            tail
        ),
        images,
    }
}

#[derive(Debug, Deserialize)]
struct CursorModelsResponse {
    #[serde(default)]
    models: Vec<String>,
}

/// Decode the model ids returned by Cursor's native
/// `agent.v1.AgentService/GetUsableModels` endpoint.
///
/// Cursor's CLI uses a raw protobuf unary response rather than the Connect
/// streaming envelope used by `Run`. The response contains repeated
/// `ModelDetails` messages in field 1, and `ModelDetails.model_id` is field 1.
/// Keep this parser deliberately small and forward-compatible: unknown fields
/// are skipped, while malformed/truncated input is rejected.
fn decode_agent_models(mut payload: &[u8]) -> Result<Vec<String>> {
    if payload.len() >= 5 && (payload[0] == 0 || payload[0] == 1) {
        let framed_len =
            u32::from_be_bytes([payload[1], payload[2], payload[3], payload[4]]) as usize;
        if framed_len == payload.len().saturating_sub(5) {
            payload = &payload[5..];
        }
    }

    let mut models = Vec::new();
    for field in protobuf_fields(payload)? {
        if field.number != 1 || field.wire_type != 2 {
            continue;
        }
        let model_id = protobuf_fields(field.data)?
            .into_iter()
            .find(|nested| nested.number == 1 && nested.wire_type == 2)
            .and_then(|nested| std::str::from_utf8(nested.data).ok())
            .map(str::trim)
            .filter(|model| !model.is_empty());
        if let Some(model) = model_id
            && !models.iter().any(|known| known == model)
        {
            models.push(model.to_string());
        }
    }
    Ok(models)
}

#[derive(Debug)]
struct ProtobufField<'a> {
    number: u64,
    wire_type: u8,
    data: &'a [u8],
}

fn protobuf_fields(mut payload: &[u8]) -> Result<Vec<ProtobufField<'_>>> {
    let mut fields = Vec::new();
    while !payload.is_empty() {
        let (tag, rest) = read_protobuf_varint(payload)?;
        payload = rest;
        let number = tag >> 3;
        let wire_type = (tag & 7) as u8;
        if number == 0 {
            anyhow::bail!("Cursor model catalog contained an invalid protobuf field number");
        }
        match wire_type {
            0 => {
                let (_, rest) = read_protobuf_varint(payload)?;
                payload = rest;
                fields.push(ProtobufField {
                    number,
                    wire_type,
                    data: &[],
                });
            }
            1 => {
                if payload.len() < 8 {
                    anyhow::bail!("Cursor model catalog protobuf was truncated");
                }
                payload = &payload[8..];
                fields.push(ProtobufField {
                    number,
                    wire_type,
                    data: &[],
                });
            }
            2 => {
                let (length, rest) = read_protobuf_varint(payload)?;
                let length = usize::try_from(length)
                    .context("Cursor model catalog protobuf length overflowed")?;
                if rest.len() < length {
                    anyhow::bail!("Cursor model catalog protobuf was truncated");
                }
                fields.push(ProtobufField {
                    number,
                    wire_type,
                    data: &rest[..length],
                });
                payload = &rest[length..];
            }
            5 => {
                if payload.len() < 4 {
                    anyhow::bail!("Cursor model catalog protobuf was truncated");
                }
                payload = &payload[4..];
                fields.push(ProtobufField {
                    number,
                    wire_type,
                    data: &[],
                });
            }
            _ => anyhow::bail!("Cursor model catalog used unsupported protobuf wire type"),
        }
    }
    Ok(fields)
}

fn read_protobuf_varint(payload: &[u8]) -> Result<(u64, &[u8])> {
    let mut value = 0u64;
    for (index, byte) in payload.iter().copied().enumerate() {
        if index >= 10 {
            anyhow::bail!("Cursor model catalog protobuf varint overflowed");
        }
        value |= u64::from(byte & 0x7f) << (index * 7);
        if byte & 0x80 == 0 {
            return Ok((value, &payload[index + 1..]));
        }
    }
    anyhow::bail!("Cursor model catalog protobuf varint was truncated")
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct PersistedCatalog {
    models: Vec<String>,
    fetched_at_rfc3339: String,
}

/// Write-only view that keeps the caller's model strings in place.
#[derive(Serialize)]
struct PersistedCatalogRef<'a> {
    models: &'a [String],
    fetched_at_rfc3339: String,
}

fn merge_cursor_models(dynamic: &[String], current: &str) -> Vec<String> {
    let mut merged = Vec::new();

    for model in dynamic {
        let trimmed = model.trim();
        if !trimmed.is_empty() && !merged.iter().any(|known| known == trimmed) {
            merged.push(trimmed.to_string());
        }
    }

    for model in AVAILABLE_MODELS {
        let trimmed = model.trim();
        if !trimmed.is_empty() && !merged.iter().any(|known| known == trimmed) {
            merged.push(trimmed.to_string());
        }
    }

    let current = current.trim();
    if !current.is_empty() && !merged.iter().any(|known| known == current) {
        merged.push(current.to_string());
    }

    merged
}

enum CursorModelsAuth<'a> {
    ApiKey(&'a str),
    Bearer(&'a str),
}

async fn fetch_available_models(
    client: &reqwest::Client,
    auth: CursorModelsAuth<'_>,
) -> Result<Vec<String>> {
    let request = client.get(MODELS_API_URL);
    let request = match auth {
        CursorModelsAuth::ApiKey(api_key) => request.basic_auth(api_key, Some("")),
        CursorModelsAuth::Bearer(access_token) => request.bearer_auth(access_token),
    };
    let response = request
        .send()
        .await
        .context("Failed to fetch Cursor model catalog")?;

    if !response.status().is_success() {
        let status = response.status();
        let body = jcode_base::util::http_error_body(response, "HTTP error").await;
        anyhow::bail!(
            "Cursor model catalog request failed ({}): {}",
            status,
            body.trim()
        );
    }

    let parsed: CursorModelsResponse = response
        .json()
        .await
        .context("Failed to decode Cursor model catalog response")?;
    Ok(parsed
        .models
        .into_iter()
        .map(|model| model.trim().to_string())
        .filter(|model| !model.is_empty())
        .collect())
}

async fn fetch_agent_models(client: &reqwest::Client, access_token: &str) -> Result<Vec<String>> {
    let host = agent_transport::agent_host();
    let url = format!("https://{host}/agent.v1.AgentService/GetUsableModels");
    let response = client
        .post(url)
        .header("authorization", format!("Bearer {access_token}"))
        .header("content-type", "application/proto")
        .header("connect-protocol-version", "1")
        .header("x-ghost-mode", "true")
        .header("x-cursor-client-type", "cli")
        .header(
            "x-cursor-client-version",
            agent_transport::cli_client_version(),
        )
        .header(
            "x-session-id",
            cursor_auth::session_id_for_access_token(access_token),
        )
        .body(Vec::<u8>::new())
        .send()
        .await
        .context("Failed to fetch Cursor AgentService model catalog")?;

    if !response.status().is_success() {
        let status = response.status();
        let body = jcode_base::util::http_error_body(response, "HTTP error").await;
        anyhow::bail!(
            "Cursor AgentService model catalog request failed ({}): {}",
            status,
            body.trim()
        );
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_AGENT_MODELS_RESPONSE_BYTES)
    {
        anyhow::bail!("Cursor AgentService model catalog response exceeded 4 MiB");
    }
    let mut response = response;
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("Failed to read Cursor AgentService model catalog")?
    {
        if body.len() as u64 + chunk.len() as u64 > MAX_AGENT_MODELS_RESPONSE_BYTES {
            anyhow::bail!("Cursor AgentService model catalog response exceeded 4 MiB");
        }
        body.extend_from_slice(&chunk);
    }
    decode_agent_models(&body)
}

fn runtime_cursor_api_key() -> Option<String> {
    jcode_base::auth::cursor::load_api_key().ok()
}

#[derive(Clone, Default)]
pub struct ToolResultMultiplexer {
    routes: Arc<Mutex<HashMap<String, mpsc::Sender<NativeToolResult>>>>,
}

impl ToolResultMultiplexer {
    pub fn new() -> Self {
        Self {
            routes: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn register(&self, stream_uuid: &str, tx: mpsc::Sender<NativeToolResult>) -> StreamGuard {
        let mut routes = self.routes.lock().unwrap_or_else(|err| err.into_inner());
        routes.insert(stream_uuid.to_string(), tx);
        StreamGuard {
            stream_uuid: stream_uuid.to_string(),
            routes: self.routes.clone(),
        }
    }

    pub fn dispatch(&self, result: NativeToolResult) -> Result<()> {
        let stream_uuid = result
            .request_id
            .split(':')
            .next()
            .unwrap_or_default()
            .to_owned();
        let mut routes = self.routes.lock().unwrap_or_else(|err| err.into_inner());
        let sender = routes
            .get(&stream_uuid)
            .context("Late or unroutable Cursor native tool result")?;
        // Never start an unbounded number of detached sends, or let one
        // stalled stream block callbacks for all other provider forks. Closing
        // a failed route makes that turn fail instead of losing a receipt.
        if let Err(error) = sender.try_send(result) {
            routes.remove(&stream_uuid);
            anyhow::bail!("Cursor native tool result route failed: {error}");
        }
        Ok(())
    }
}

pub struct StreamGuard {
    stream_uuid: String,
    routes: Arc<Mutex<HashMap<String, mpsc::Sender<NativeToolResult>>>>,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.routes
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&self.stream_uuid);
    }
}

async fn forward_turn(
    tx: mpsc::Sender<Result<StreamEvent>>,
    guard: StreamGuard,
    turn: impl Future<Output = Result<()>>,
) {
    // Consumer cancellation also covers credential resolution, handshakes,
    // receipt waits and a stream which never emits another byte.
    let result = tokio::select! {
        biased;
        _ = tx.closed() => return,
        result = turn => result,
    };
    drop(guard);
    if let Err(error) = result {
        let _ = tx.send(Err(error)).await;
    }
}

struct CursorCatalog {
    models: Vec<String>,
    default_model: String,
}

impl Default for CursorCatalog {
    fn default() -> Self {
        Self {
            models: Vec::new(),
            default_model: DEFAULT_MODEL.to_owned(),
        }
    }
}

/// Fetched catalog every runtime in this process reads. `MultiProvider::fork`
/// builds a fresh runtime per session, and only one of them is admitted to
/// fetch per refresh window, so the result must reach all of them.
fn shared_catalog() -> Arc<RwLock<CursorCatalog>> {
    #[cfg(test)]
    {
        Arc::default()
    }
    #[cfg(not(test))]
    {
        static SHARED: std::sync::LazyLock<Arc<RwLock<CursorCatalog>>> =
            std::sync::LazyLock::new(Arc::default);
        SHARED.clone()
    }
}

pub struct CursorCliProvider {
    client: reqwest::Client,
    /// Only unused, unconfigured forks follow the shared catalog default.
    pinned_model: RwLock<Option<String>>,
    catalog: Arc<RwLock<CursorCatalog>>,
    /// `/fast` override. `None` keeps the model's own default (Composer runs
    /// Fast, other models run Standard unless their id carries `-fast`).
    fast: Arc<RwLock<Option<bool>>>,
    /// Reasoning level chosen for a model the catalog lists once per level.
    /// `model` then holds the shared stem and this picks the concrete id.
    effort: Arc<RwLock<Option<String>>>,
    multiplexer: ToolResultMultiplexer,
    result_tx: NativeToolResultSender,
    loop_started: Arc<std::sync::atomic::AtomicBool>,
    result_rx: Arc<Mutex<Option<mpsc::Receiver<NativeToolResult>>>>,
}

impl CursorCliProvider {
    fn persisted_catalog_path() -> Result<std::path::PathBuf> {
        Ok(jcode_base::storage::app_config_dir()?.join("cursor_models_cache.json"))
    }

    fn load_persisted_catalog() -> Option<PersistedCatalog> {
        let path = Self::persisted_catalog_path().ok()?;
        jcode_base::storage::read_json(&path)
            .ok()
            .filter(|catalog: &PersistedCatalog| !catalog.models.is_empty())
    }

    fn persist_catalog(models: &[String]) {
        if models.is_empty() {
            return;
        }
        let Ok(path) = Self::persisted_catalog_path() else {
            return;
        };
        let payload = PersistedCatalogRef {
            models,
            fetched_at_rfc3339: Utc::now().to_rfc3339(),
        };
        if let Err(error) = jcode_base::storage::write_json(&path, &payload) {
            jcode_base::logging::warn(&format!(
                "Failed to persist Cursor model catalog {}: {}",
                path.display(),
                error
            ));
        }
    }

    /// Every concrete catalog id, fetched and built in, before any grouping.
    fn catalog_ids(&self) -> Vec<String> {
        let dynamic = self
            .catalog
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .models
            .clone();
        merge_cursor_models(&dynamic, "")
    }

    /// Levels the catalog offers for the current model, weakest first. Empty
    /// unless the model is a stem shared by two or more levelled ids.
    fn effort_levels(&self) -> Vec<&'static str> {
        let ids = self.catalog_ids();
        jcode_provider_core::effort_variants::variant_levels(
            ids.iter().map(String::as_str),
            &self.model(),
        )
    }

    /// The id sent to Cursor: the current model, or for a grouped model the
    /// concrete id at the chosen level.
    fn concrete_model(&self) -> String {
        let model = self.model();
        self.model_with_effort(model, &self.catalog_ids())
    }

    fn model_with_effort(&self, model: String, ids: &[String]) -> String {
        let levels = jcode_provider_core::effort_variants::variant_levels(
            ids.iter().map(String::as_str),
            &model,
        );
        let Some(level) = self.reasoning_effort_in(&levels) else {
            return model;
        };
        jcode_provider_core::effort_variants::concrete_variant_id(
            ids.iter().map(String::as_str),
            &model,
            level,
        )
        .map_or(model, str::to_string)
    }

    fn reasoning_effort_in(&self, levels: &[&'static str]) -> Option<&'static str> {
        let chosen = self
            .effort
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        chosen
            .and_then(|chosen| levels.iter().copied().find(|level| *level == chosen))
            .or_else(|| jcode_provider_core::effort_variants::default_variant_effort(levels))
    }

    #[cfg(test)]
    fn apply_catalog(&self, models: Vec<String>) {
        self.install_catalog(&models);
    }

    fn update_catalog(catalog: &mut CursorCatalog, models: &[String]) {
        let candidates = [DEFAULT_MODEL, catalog.default_model.as_str()]
            .into_iter()
            .chain(models.iter().map(|model| model.trim()).filter(|model| {
                model.strip_prefix("composer-").is_some_and(|version| {
                    version.split('.').all(|part| {
                        !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
                    })
                })
            }))
            .collect::<Vec<_>>();
        if let Some(model) =
            jcode_base::provider_catalog::ranked_flagship_for_provider("cursor", &candidates)
        {
            catalog.default_model = model;
        }
        catalog.models = models.to_vec();
    }

    fn model_for_turn(&self) -> (String, Vec<String>) {
        let mut pinned = self
            .pinned_model
            .write()
            .unwrap_or_else(|err| err.into_inner());
        let catalog = self.catalog.read().unwrap_or_else(|err| err.into_inner());
        let model = pinned.get_or_insert_with(|| catalog.default_model.clone());
        (model.clone(), catalog.models.clone())
    }

    /// Replace this runtime's fetched list. Returns a short diff when it changed.
    fn install_catalog(&self, models: &[String]) -> Option<String> {
        let mut catalog = self
            .catalog
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let current = &catalog.models;
        if models.is_empty() || current.as_slice() == models {
            return None;
        }
        let added: Vec<&str> = models
            .iter()
            .filter(|model| !current.contains(model))
            .map(String::as_str)
            .collect();
        let removed: Vec<&str> = current
            .iter()
            .filter(|model| !models.contains(model))
            .map(String::as_str)
            .collect();
        let diff = format!(
            "{} models (added: [{}]; removed: [{}])",
            models.len(),
            added.join(", "),
            removed.join(", ")
        );
        Self::update_catalog(&mut catalog, models);
        Some(diff)
    }

    async fn fetch_catalog(&self) -> Result<Vec<String>> {
        // Prefer the API key endpoint for backwards compatibility. When no
        // key is configured, use the same managed/IDE OAuth resolution as the
        // native AgentService transport. This is read-only and failures retain
        // the static and persisted fallback catalog.
        if let Some(api_key) = runtime_cursor_api_key() {
            return fetch_available_models(&self.client, CursorModelsAuth::ApiKey(&api_key)).await;
        }
        match cursor_auth::resolve_direct_tokens(&self.client).await {
            Ok(tokens) => match fetch_agent_models(&self.client, &tokens.access_token).await {
                Ok(models) if !models.is_empty() => Ok(models),
                Ok(_) => {
                    fetch_available_models(
                        &self.client,
                        CursorModelsAuth::Bearer(&tokens.access_token),
                    )
                    .await
                }
                Err(agent_error) => fetch_available_models(
                    &self.client,
                    CursorModelsAuth::Bearer(&tokens.access_token),
                )
                .await
                .with_context(|| format!("AgentService discovery also failed: {agent_error:#}")),
            },
            Err(error) => Err(error).context("no Cursor API key or OAuth credentials"),
        }
    }

    async fn refresh_catalog(&self, force: bool) -> Result<()> {
        if !jcode_base::provider::begin_cursor_model_catalog_refresh(force) {
            // Another runtime fetched recently or is fetching now, into the
            // shared list this runtime reads.
            return Ok(());
        }
        let fetched = self.fetch_catalog().await;
        jcode_base::provider::finish_cursor_model_catalog_refresh(
            fetched.as_deref().unwrap_or_default(),
        );
        let models = match fetched {
            Ok(models) => models,
            Err(err) => {
                jcode_base::logging::warn(&format!(
                    "Cursor model catalog refresh failed; keeping fallback list: {}",
                    err
                ));
                return Err(err);
            }
        };
        if models.is_empty() {
            return Ok(());
        }
        if let Some(diff) = self.install_catalog(&models) {
            jcode_base::logging::info(&format!("Cursor model catalog changed: {diff}"));
            Self::persist_catalog(&models);
        }
        Ok(())
    }

    fn ensure_forwarder_loop(&self) {
        if !self
            .loop_started
            .swap(true, std::sync::atomic::Ordering::SeqCst)
            && let Ok(mut rx_opt) = self.result_rx.lock()
            && let Some(mut rx) = rx_opt.take()
        {
            let multiplexer = self.multiplexer.clone();
            tokio::spawn(async move {
                while let Some(result) = rx.recv().await {
                    if let Err(error) = multiplexer.dispatch(result) {
                        jcode_base::logging::warn(&error.to_string());
                    }
                }
            });
        }
    }

    pub fn new() -> Self {
        let pinned_model = jcode_env::var("JCODE_CURSOR_MODEL")
            .ok()
            .map(|model| jcode_provider_core::strip_own_model_prefix(&model, "cursor:").to_owned())
            .filter(|model| !model.is_empty());
        let multiplexer = ToolResultMultiplexer::new();
        let (result_tx, result_rx) = mpsc::channel::<NativeToolResult>(64);
        let provider = Self {
            client: jcode_provider_core::shared_http_client(),
            pinned_model: RwLock::new(pinned_model),
            catalog: shared_catalog(),
            fast: Arc::new(RwLock::new(None)),
            effort: Arc::new(RwLock::new(None)),
            multiplexer,
            result_tx,
            loop_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            result_rx: Arc::new(Mutex::new(Some(result_rx))),
        };
        {
            let mut catalog = provider
                .catalog
                .write()
                .unwrap_or_else(|err| err.into_inner());
            if catalog.models.is_empty()
                && let Some(saved) = Self::load_persisted_catalog()
            {
                Self::update_catalog(&mut catalog, &saved.models);
            }
        }
        provider
    }
}

impl Default for CursorCliProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Provider for CursorCliProvider {
    async fn complete(
        &self,
        messages: &[Message],
        tools: &[ToolDefinition],
        system: &str,
        resume_session_id: Option<&str>,
    ) -> Result<EventStream> {
        let CursorPrompt {
            text: prompt,
            images,
        } = build_cli_prompt(system, messages);
        let (model, model_catalog) = self.model_for_turn();
        let model = self.model_with_effort(model, &merge_cursor_models(&model_catalog, ""));
        let payload = canonical_input_payload(&model, system, &prompt);
        let prompt_items = std::slice::from_ref(
            payload
                .get("prompt")
                .context("canonical Cursor payload is missing its prompt")?,
        );
        let system_value = payload.get("system").filter(|value| !value.is_null());
        jcode_provider_core::fingerprint::log_provider_canonical_input(
            "cursor",
            &model,
            "cursor_cli_prompt",
            &payload,
            prompt_items,
            system_value,
            None,
            Some(0),
            &[
                ("logical_message_count", messages.len().to_string()),
                ("advertised_tool_count", tools.len().to_string()),
            ],
        );
        let client = self.client.clone();
        let resume_session_id = resume_session_id.map(str::to_string);
        let (tx, rx) = mpsc::channel::<Result<jcode_message_types::StreamEvent>>(100);
        let stream_uuid = uuid::Uuid::new_v4().to_string();
        let (tool_result_tx, tool_result_rx) = mpsc::channel::<NativeToolResult>(16);
        let stream_guard = self.multiplexer.register(&stream_uuid, tool_result_tx);
        let tools = tools.to_vec();
        let system = system.to_string();
        self.ensure_forwarder_loop();
        let fast_override = *self
            .fast
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        tokio::spawn(async move {
            let turn = run_native_text_command(
                client,
                tx.clone(),
                &prompt,
                &images,
                &model,
                fast_override,
                &model_catalog,
                None,
                resume_session_id.as_deref(),
                &stream_uuid,
                &tools,
                &system,
                tool_result_rx,
            );
            forward_turn(tx, stream_guard, turn).await;
        });

        Ok(Box::pin(ReceiverStream::new(rx)))
    }

    fn name(&self) -> &'static str {
        "cursor"
    }

    fn model(&self) -> String {
        self.pinned_model
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .unwrap_or_else(|| {
                self.catalog
                    .read()
                    .unwrap_or_else(|err| err.into_inner())
                    .default_model
                    .clone()
            })
    }

    fn set_model(&self, model: &str) -> Result<()> {
        // See `strip_own_model_prefix`: `--provider cursor` routes through this
        // runtime directly, so session restore hands it `cursor:<model>`.
        let trimmed = jcode_provider_core::strip_own_model_prefix(model, "cursor:");
        if trimmed.is_empty() {
            anyhow::bail!("Cursor model cannot be empty");
        }
        let ids = self.catalog_ids();
        let (stem, level) =
            match jcode_provider_core::effort_variants::split_effort_variant(trimmed) {
                Some((stem, level))
                    if !jcode_provider_core::effort_variants::variant_levels(
                        ids.iter().map(String::as_str),
                        &stem,
                    )
                    .is_empty() =>
                {
                    (stem, Some(level.to_string()))
                }
                _ => (trimmed.to_string(), None),
            };
        let grouped = !jcode_provider_core::effort_variants::variant_levels(
            ids.iter().map(String::as_str),
            &stem,
        )
        .is_empty();
        *self
            .pinned_model
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(stem);
        let mut effort = self
            .effort
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if level.is_some() || !grouped {
            *effort = level;
        }
        Ok(())
    }

    fn reasoning_effort(&self) -> Option<String> {
        self.reasoning_effort_in(&self.effort_levels())
            .map(str::to_string)
    }

    fn set_reasoning_effort(&self, effort: &str) -> Result<()> {
        let levels = self.effort_levels();
        if levels.is_empty() {
            anyhow::bail!(
                "Cursor model '{}' does not support reasoning effort switching",
                self.model()
            );
        }
        let requested = effort.trim().to_ascii_lowercase();
        let chosen = match requested.as_str() {
            "" | "default" | "auto" => None,
            level => Some(
                levels
                    .iter()
                    .find(|candidate| **candidate == level)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "Invalid reasoning effort '{level}' for Cursor model '{}'. Valid values: {}",
                            self.model(),
                            levels.join(", ")
                        )
                    })?
                    .to_string(),
            ),
        };
        *self
            .effort
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = chosen;
        Ok(())
    }

    fn available_efforts(&self) -> Vec<&'static str> {
        self.effort_levels()
    }

    fn catalog_default_pending(&self) -> bool {
        self.pinned_model
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .is_none()
    }

    fn mark_catalog_default_for(&self, model: &str) {
        if jcode_env::var_os("JCODE_CURSOR_MODEL").is_some() {
            return;
        }
        let model = jcode_provider_core::strip_own_model_prefix(model, "cursor:");
        let mut pinned = self.pinned_model.write().unwrap_or_else(|p| p.into_inner());
        if pinned.as_deref() == Some(model)
            && (model == DEFAULT_MODEL
                || self
                    .catalog
                    .read()
                    .unwrap_or_else(|p| p.into_inner())
                    .default_model
                    == model)
        {
            *pinned = None;
        }
    }

    fn available_models(&self) -> Vec<&'static str> {
        AVAILABLE_MODELS.to_vec()
    }

    fn available_models_for_switching(&self) -> Vec<String> {
        self.available_models_display()
    }

    fn available_models_display(&self) -> Vec<String> {
        let mut names = Vec::new();
        for route in self.model_routes() {
            if !names.contains(&route.model) {
                names.push(route.model);
            }
        }
        names
    }

    fn model_routes(&self) -> Vec<jcode_provider_core::ModelRoute> {
        let routes = self
            .catalog_ids()
            .into_iter()
            .map(|model| jcode_provider_core::ModelRoute {
                speed_options: Vec::new(),
                reasoning_efforts: None,
                model,
                provider: "Cursor".to_string(),
                api_method: "cursor".to_string(),
                available: true,
                detail: String::new(),
                usage: None,
                cheapness: None,
                account: None,
                icon: None,
            })
            .collect();
        // One row per model: ids that differ only by reasoning level group
        // under their stem, and the level is picked with the effort control.
        let mut routes = jcode_provider_core::effort_variants::group_effort_variant_routes(routes);
        let current = self.model();
        if !current.trim().is_empty() && !routes.iter().any(|route| route.model == current) {
            let mut route =
                routes
                    .first()
                    .cloned()
                    .unwrap_or_else(|| jcode_provider_core::ModelRoute {
                        speed_options: Vec::new(),
                        reasoning_efforts: None,
                        model: String::new(),
                        provider: "Cursor".to_string(),
                        api_method: "cursor".to_string(),
                        available: true,
                        detail: String::new(),
                        usage: None,
                        cheapness: None,
                        account: None,
                        icon: None,
                    });
            route.model = current;
            route.reasoning_efforts = None;
            routes.push(route);
        }
        routes
    }

    async fn prefetch_models(&self) -> Result<()> {
        self.refresh_catalog(false).await
    }

    async fn refresh_model_catalog(
        &self,
    ) -> Result<jcode_provider_core::ModelCatalogRefreshSummary> {
        let before_models = self.available_models_display();
        let before_routes = self.model_routes();
        self.refresh_catalog(true).await?;
        Ok(jcode_provider_core::summarize_model_catalog_refresh(
            before_models,
            self.available_models_display(),
            before_routes,
            self.model_routes(),
        ))
    }

    fn handles_tools_internally(&self) -> bool {
        true
    }

    fn supports_compaction(&self) -> bool {
        // complete_simple uses build_cli_prompt, which truncates long prompts.
        // Do not mark history summarized when the summary request can silently
        // omit its oldest messages. Enable only with a non-truncating path.
        false
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(Self {
            client: self.client.clone(),
            pinned_model: RwLock::new(
                self.pinned_model
                    .read()
                    .unwrap_or_else(|err| err.into_inner())
                    .clone(),
            ),
            catalog: self.catalog.clone(),
            fast: Arc::new(RwLock::new(
                *self
                    .fast
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            )),
            effort: Arc::new(RwLock::new(
                self.effort
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone(),
            )),
            multiplexer: self.multiplexer.clone(),
            result_tx: self.result_tx.clone(),
            loop_started: self.loop_started.clone(),
            result_rx: self.result_rx.clone(),
        })
    }

    fn native_result_sender(&self) -> Option<NativeToolResultSender> {
        self.ensure_forwarder_loop();
        Some(self.result_tx.clone())
    }

    /// Cursor carries speed as a separate `fast` model param rather than as a
    /// service tier, but `/fast` maps onto it naturally: `priority` pins Fast,
    /// `off` pins Standard. Report the effective state for the current model.
    fn service_tier(&self) -> Option<String> {
        let fast_override = *self
            .fast
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        agent_transport::resolve_model_id(&self.concrete_model(), fast_override)
            .fast
            .then(|| "priority".to_string())
    }

    fn set_service_tier(&self, service_tier: &str) -> Result<()> {
        let value = match service_tier.trim().to_ascii_lowercase().as_str() {
            "priority" | "fast" | "on" | "true" => Some(true),
            "off" | "standard" | "false" | "none" => Some(false),
            "default" | "auto" | "" => None,
            other => anyhow::bail!(
                "Unsupported Cursor speed '{other}'. Use 'priority' (fast) or 'off' (standard)."
            ),
        };
        *self
            .fast
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = value;
        Ok(())
    }

    fn available_service_tiers(&self) -> Vec<&'static str> {
        vec!["priority", "off"]
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_native_text_command(
    client: reqwest::Client,
    tx: mpsc::Sender<Result<StreamEvent>>,
    prompt: &str,
    images: &[CursorImage],
    model: &str,
    fast_override: Option<bool>,
    model_catalog: &[String],
    _account_label: Option<&str>,
    resume_session_id: Option<&str>,
    stream_uuid: &str,
    tools: &[ToolDefinition],
    system: &str,
    mut tool_result_rx: mpsc::Receiver<NativeToolResult>,
) -> Result<()> {
    let tokens = cursor_auth::resolve_direct_tokens(&client).await?;

    // Cursor rejects some bare base ids (`grok-4.6`, `claude-opus-5-5`) and only
    // serves the exact ids in its catalog, so model resolution needs it. The
    // catalog is normally prefetched in the background, but a first turn can
    // race that. Fetch it inline (bounded) when we have nothing yet.
    let fetched_catalog;
    let model_catalog = if model_catalog.is_empty() {
        fetched_catalog = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fetch_agent_models(&client, &tokens.access_token),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
        fetched_catalog.as_slice()
    } else {
        model_catalog
    };

    // The current Cursor agent transport (`agent.v1.AgentService/Run`) is a
    // paced bidirectional Connect/HTTP2 stream. The old
    // `ChatService/StreamUnifiedChatWithTools` endpoint was decommissioned for
    // API-key / CLI tokens and now returns "Update Required"/payment errors.
    let request = agent_transport::TurnRequest {
        prompt,
        images,
        model,
        fast_override,
        model_catalog,
        logical_session_id: resume_session_id,
        stream_uuid,
        tools,
        system,
    };
    let first_result = agent_transport::run_agent_turn(
        &tokens.access_token,
        request,
        &mut tool_result_rx,
        tx.clone(),
    )
    .await;

    match first_result {
        Ok(()) => Ok(()),
        Err(err) if !tx.is_closed() && err.is::<agent_transport::PreAcceptanceAuth>() => {
            let refreshed = cursor_auth::refresh_resolved_tokens(&client, &tokens)
                .await
                .with_context(|| {
                    format!("Cursor token was rejected and refresh also failed after: {err:#}")
                })?;
            agent_transport::run_agent_turn(
                &refreshed.access_token,
                request,
                &mut tool_result_rx,
                tx,
            )
            .await
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod catalog_persistence_tests {
    use super::*;

    #[test]
    fn borrowed_catalog_matches_owned_json_without_copying_models() {
        for models in [
            Vec::<String>::new(),
            vec![
                "future-cursor-model-2099".to_string(),
                "模型-🦀".to_string(),
                "escaped-\"model\"\\path\n\t".to_string(),
            ],
        ] {
            let timestamp = "2026-11-16T06:29:12.910+00:00";
            let legacy = PersistedCatalog {
                models: models.clone(),
                fetched_at_rfc3339: timestamp.to_string(),
            };
            let borrowed = PersistedCatalogRef {
                models: &models,
                fetched_at_rfc3339: timestamp.to_string(),
            };
            assert_eq!(borrowed.models.as_ptr(), models.as_ptr());
            for (view, source) in borrowed.models.iter().zip(&models) {
                assert!(std::ptr::eq(view, source));
                assert_eq!(view.as_ptr(), source.as_ptr());
            }
            assert_eq!(
                serde_json::to_vec(&borrowed).unwrap(),
                serde_json::to_vec(&legacy).unwrap()
            );
            assert_eq!(
                serde_json::to_vec_pretty(&borrowed).unwrap(),
                serde_json::to_vec_pretty(&legacy).unwrap()
            );
            let round_trip: PersistedCatalog =
                serde_json::from_slice(&serde_json::to_vec(&borrowed).unwrap()).unwrap();
            assert_eq!(round_trip.models, models);
            assert_eq!(round_trip.fetched_at_rfc3339, timestamp);
        }
    }
}

#[cfg(test)]
mod canonical_input_tests {
    use super::*;
    use jcode_provider_core::fingerprint::stable_hash_json;

    #[test]
    fn prompt_sends_newest_screenshots_as_bytes_and_marks_the_rest() {
        use base64::Engine as _;
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let mut messages = (0..MAX_ATTACHED_IMAGES as u8)
            .map(|n| Message::user_with_images("shot", vec![("image/png".into(), encode(&[n]))]))
            .collect::<Vec<_>>();
        messages.insert(
            0,
            Message::user_with_images("old", vec![("image/png".into(), encode(b"old"))]),
        );
        messages.push(Message::user_with_images(
            "tiff",
            vec![("image/tiff".into(), encode(b"tiff"))],
        ));

        let prompt = build_cli_prompt("", &messages);

        let sent = prompt
            .images
            .iter()
            .map(|i| i.data.clone())
            .collect::<Vec<_>>();
        let newest = (0..MAX_ATTACHED_IMAGES as u8)
            .map(|n| vec![n])
            .collect::<Vec<_>>();
        assert_eq!(sent, newest);
        assert!(prompt.text.contains("[image 1: attached to this request]"));
        assert!(
            prompt
                .text
                .contains(&format!("[image {MAX_ATTACHED_IMAGES}: attached"))
        );
        assert!(prompt.text.contains("only the newest"));
        assert!(prompt.text.contains("unsupported or unreadable image/tiff"));
    }

    #[test]
    fn borrowed_cursor_fingerprint_matches_legacy_payload() {
        for system in ["", " \t\n", "  系統 🦀\nkeep whitespace  "] {
            let model = "cursor-test-model";
            let prompt = build_cli_prompt(system, &[]).text;
            let original_prompt = prompt.clone();
            let original_ptr = prompt.as_ptr();
            let legacy_items = vec![Value::String(prompt.clone())];
            let legacy_system =
                (!system.trim().is_empty()).then(|| Value::String(system.to_string()));
            let legacy_payload = json!({
                "model": model,
                "system": legacy_system.as_ref(),
                "prompt": &prompt,
            });
            let payload = canonical_input_payload(model, system, &prompt);
            let items = std::slice::from_ref(payload.get("prompt").unwrap());
            let system_value = payload.get("system").filter(|value| !value.is_null());

            assert_eq!(payload.as_object().unwrap().len(), 3);
            assert_eq!(payload, legacy_payload);
            assert_eq!(
                serde_json::to_vec(&payload).unwrap(),
                serde_json::to_vec(&legacy_payload).unwrap()
            );
            assert_eq!(
                stable_hash_json(&payload),
                stable_hash_json(&legacy_payload)
            );
            assert_eq!(items.len(), 1);
            assert!(std::ptr::eq(&items[0], &payload["prompt"]));
            assert_eq!(items, legacy_items);
            assert_eq!(stable_hash_json(items), stable_hash_json(&legacy_items));
            assert_eq!(
                stable_hash_json(&items[0]),
                stable_hash_json(&legacy_items[0])
            );
            assert_eq!(system_value, legacy_system.as_ref());
            assert_eq!(
                system_value.map(stable_hash_json),
                legacy_system.as_ref().map(stable_hash_json)
            );
            assert_eq!(payload["system"].is_null(), system.trim().is_empty());
            assert_eq!(payload["prompt"].as_str(), Some(original_prompt.as_str()));
            assert_eq!(prompt, original_prompt);
            assert_eq!(prompt.as_ptr(), original_ptr);
            // Like the CLI task, the caller can still move the original allocation.
            let moved_prompt = prompt;
            assert_eq!(moved_prompt.as_ptr(), original_ptr);
        }
    }
}

#[cfg(test)]
#[path = "cursor_tests.rs"]
mod cursor_tests;

#[cfg(test)]
mod live_image_tests {
    use super::*;

    fn solid_png(rgb: [u8; 3], side: u32) -> Vec<u8> {
        use std::io::Write as _;
        fn crc32(bytes: &[u8]) -> u32 {
            let mut crc = !0u32;
            for &b in bytes {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if crc & 1 == 1 {
                        0xEDB8_8320 ^ (crc >> 1)
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }
        fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
            out.extend((data.len() as u32).to_be_bytes());
            let mut body = kind.to_vec();
            body.extend(data);
            out.extend(&body);
            out.extend(crc32(&body).to_be_bytes());
        }
        let mut ihdr = side.to_be_bytes().to_vec();
        ihdr.extend(side.to_be_bytes());
        ihdr.extend([8, 2, 0, 0, 0]);
        let mut row = vec![0];
        row.extend(rgb.repeat(side as usize));
        let raw = row.repeat(side as usize);
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(&raw).unwrap();
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(&mut png, b"IHDR", &ihdr);
        chunk(&mut png, b"IDAT", &z.finish().unwrap());
        chunk(&mut png, b"IEND", &[]);
        png
    }

    /// Live: `JCODE_CURSOR_LIVE_MODEL=grok-4.6 cargo test -p jcode-provider-cursor-runtime
    /// --lib live_cursor_model_sees_the_attached_image -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "needs a logged-in Cursor account"]
    async fn live_cursor_model_sees_the_attached_image() {
        use base64::Engine as _;
        let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
        let png = solid_png([220, 20, 20], 64);
        let message = Message::user_with_images(
            "What single colour fills the attached image? Answer with one word.",
            vec![(
                "image/png".into(),
                base64::engine::general_purpose::STANDARD.encode(png),
            )],
        );
        let prompt = build_cli_prompt("", &[message]);
        assert_eq!(prompt.images.len(), 1);
        let model = jcode_env::var("JCODE_CURSOR_LIVE_MODEL").unwrap_or("composer-2.5".into());
        let (tx, mut rx) = mpsc::channel(256);
        let (_tool_tx, tool_rx) = mpsc::channel(1);
        let run = run_native_text_command(
            reqwest::Client::new(),
            tx,
            &prompt.text,
            &prompt.images,
            &model,
            None,
            &[],
            None,
            None,
            "live-image",
            &[],
            "",
            tool_rx,
        );
        let collect = async {
            let mut text = String::new();
            while let Some(event) = rx.recv().await {
                match event {
                    Ok(StreamEvent::TextDelta(delta)) => text.push_str(&delta),
                    Ok(StreamEvent::MessageEnd { .. }) => break,
                    Err(err) => panic!("stream error: {err:#}"),
                    _ => {}
                }
            }
            text
        };
        let (result, text) = tokio::join!(run, collect);
        result.unwrap();
        println!("{model} answered: {text}");
        assert!(text.to_lowercase().contains("red"), "{text}");
    }
}
