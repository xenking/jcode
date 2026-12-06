use anyhow::{Context, Result};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Client;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const CURSOR_API_BASE: &str = "https://api2.cursor.sh";
const CURSOR_OAUTH_CLIENT_ID: &str = "KbZUR41cY7W6zRSdpSUJ7I7mLYBKOCmB";
pub(crate) const CURSOR_AUTH_FILE_SOURCE_ID: &str = "cursor_auth_json";
const CURSOR_VSCDB_SOURCE_ID: &str = "cursor_vscdb";
const CURSOR_DIRECT_CLIENT_VERSION_DEFAULT: &str = "3.8.24";

pub mod login;
use login::{CURSOR_LOGIN_SOURCE, load_login};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalCursorAuthSource {
    CursorAuthFile,
    CursorVscdb,
}

impl ExternalCursorAuthSource {
    pub fn source_id(self) -> &'static str {
        match self {
            Self::CursorAuthFile => CURSOR_AUTH_FILE_SOURCE_ID,
            Self::CursorVscdb => CURSOR_VSCDB_SOURCE_ID,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::CursorAuthFile => "Cursor auth.json",
            Self::CursorVscdb => "Cursor IDE state.vscdb",
        }
    }

    pub fn path(self) -> Result<PathBuf> {
        match self {
            Self::CursorAuthFile => cursor_auth_file_path(),
            Self::CursorVscdb => find_cursor_vscdb(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorDirectTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub source: &'static str,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CursorAuthFileData {
    access_token: Option<String>,
    refresh_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CursorRefreshResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    should_logout: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CursorApiKeyExchangeResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JwtClaims {
    exp: Option<u64>,
}

#[derive(Debug, Serialize)]
struct CursorRefreshRequest<'a> {
    grant_type: &'static str,
    client_id: &'static str,
    refresh_token: &'a str,
}

/// Whether direct Cursor native auth is available without relying on cursor-agent runtime.
pub fn has_cursor_native_auth() -> bool {
    load_access_token_from_env_or_file().is_ok()
        || has_cursor_vscdb_token()
        || load_api_key().is_ok()
}

/// Which trusted Cursor sources hold a usable token: `(auth.json, state.vscdb)`.
pub fn trusted_external_token_sources() -> (bool, bool) {
    (has_cursor_auth_file_token(), has_cursor_vscdb_token())
}

/// Check whether a trusted Cursor auth.json contains a usable direct access token.
fn has_cursor_auth_file_token() -> bool {
    let Ok(file_path) = cursor_auth_file_path() else {
        return false;
    };
    auth_file_trusted(&file_path)
        && load_access_token_from_env_or_file()
            .map(|tokens| tokens.source == "cursor_auth_file")
            .unwrap_or(false)
}

/// Cursor's auth.json exists and the user has trusted it.
fn auth_file_trusted(path: &Path) -> bool {
    path.exists()
        && crate::auth::external_trust::source_allowed_for_path(CURSOR_AUTH_FILE_SOURCE_ID, path)
}

/// Cursor's state.vscdb exists and the user has trusted it.
fn vscdb_trusted() -> bool {
    find_cursor_vscdb().is_ok_and(|path| {
        crate::auth::external_trust::source_allowed_for_path(CURSOR_VSCDB_SOURCE_ID, &path)
    })
}

fn non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// The tokens in a Cursor `auth.json`, `None` when it holds no access token.
fn read_auth_file_tokens(file_path: &Path) -> Result<Option<CursorDirectTokens>> {
    let safe_path = crate::storage::validate_external_auth_file(file_path)?;
    let raw = std::fs::read_to_string(&safe_path)
        .with_context(|| format!("Failed to read {}", file_path.display()))?;
    let parsed: CursorAuthFileData = serde_json::from_str(&raw)
        .with_context(|| format!("Failed to parse {}", file_path.display()))?;
    Ok(parsed
        .access_token
        .as_deref()
        .and_then(non_empty)
        .map(|access_token| CursorDirectTokens {
            access_token,
            refresh_token: parsed.refresh_token.as_deref().and_then(non_empty),
            source: "cursor_auth_file",
        }))
}

pub(crate) fn preferred_external_auth_source() -> Option<ExternalCursorAuthSource> {
    if cursor_auth_file_path()
        .map(|path| path.exists())
        .unwrap_or(false)
    {
        return Some(ExternalCursorAuthSource::CursorAuthFile);
    }

    if cursor_vscdb_paths().into_iter().any(|path| path.exists()) {
        return Some(ExternalCursorAuthSource::CursorVscdb);
    }

    None
}

pub fn has_unconsented_external_auth() -> Option<ExternalCursorAuthSource> {
    let source = preferred_external_auth_source()?;
    let allowed = source.path().is_ok_and(|path| {
        crate::auth::external_trust::source_allowed_for_path(source.source_id(), &path)
    });
    if allowed { None } else { Some(source) }
}

pub fn trust_external_auth_source(source: ExternalCursorAuthSource) -> Result<()> {
    crate::auth::external_trust::allow_source_for_path(source.source_id(), &source.path()?)?;
    super::AuthStatus::invalidate_cache();
    Ok(())
}

/// Resolve the advertised client version for native Cursor API requests.
pub fn cursor_direct_client_version() -> String {
    jcode_env::var("JCODE_CURSOR_CLIENT_VERSION")
        .ok()
        .map(|raw| raw.trim().to_string())
        .filter(|raw| !raw.is_empty())
        .unwrap_or_else(|| CURSOR_DIRECT_CLIENT_VERSION_DEFAULT.to_string())
}
/// Check if Cursor IDE's local vscdb has an access token.
pub(crate) fn has_cursor_vscdb_token() -> bool {
    vscdb_trusted() && read_vscdb_token().is_ok()
}

/// Read access token from Cursor IDE's SQLite storage (state.vscdb).
/// Uses the `sqlite3` CLI to avoid adding a native dependency.
fn read_vscdb_token() -> Result<String> {
    let db_path = find_cursor_vscdb()?;
    read_vscdb_key(&db_path, "cursorAuth/accessToken")
}

/// Read refresh token from Cursor IDE's SQLite storage (state.vscdb).
fn read_vscdb_refresh_token() -> Result<String> {
    let db_path = find_cursor_vscdb()?;
    read_vscdb_key(&db_path, "cursorAuth/refreshToken")
}

/// The email Cursor IDE is signed in with, read from its local state. Only
/// the address is read, never a token.
pub(crate) fn vscdb_cached_email() -> Option<String> {
    let path = cursor_vscdb_paths()
        .into_iter()
        .find(|path| path.exists())?;
    read_vscdb_key(&path, "cursorAuth/cachedEmail").ok()
}

/// Find the Cursor vscdb file on this platform.
fn find_cursor_vscdb() -> Result<PathBuf> {
    let candidates = cursor_vscdb_paths();
    for path in &candidates {
        if path.exists() {
            return crate::storage::validate_external_auth_file(path);
        }
    }
    anyhow::bail!("Cursor state.vscdb not found (is Cursor IDE installed?)")
}

/// Platform-specific candidate paths for Cursor's state.vscdb.
fn cursor_vscdb_paths() -> Vec<PathBuf> {
    #[cfg(target_os = "linux")]
    let relatives = [
        ".config/Cursor/User/globalStorage/state.vscdb",
        ".config/cursor/User/globalStorage/state.vscdb",
    ];
    #[cfg(target_os = "macos")]
    let relatives = [
        "Library/Application Support/Cursor/User/globalStorage/state.vscdb",
        "Library/Application Support/cursor/User/globalStorage/state.vscdb",
    ];
    #[cfg(target_os = "windows")]
    let relatives = [
        "AppData/Roaming/Cursor/User/globalStorage/state.vscdb",
        "AppData/Roaming/cursor/User/globalStorage/state.vscdb",
    ];
    // Other Unix platforms (e.g. FreeBSD) follow the XDG-style layout like Linux.
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    let relatives = [
        ".config/Cursor/User/globalStorage/state.vscdb",
        ".config/cursor/User/globalStorage/state.vscdb",
    ];

    relatives
        .into_iter()
        .filter_map(|relative| crate::storage::user_home_path(relative).ok())
        .collect()
}

/// Read a key from Cursor's SQLite state directly. Authentication must not
/// depend on an external `sqlite3` executable being installed.
fn read_vscdb_key(db_path: &PathBuf, key: &str) -> Result<String> {
    let connection = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
            | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("Failed to open Cursor state at {}", db_path.display()))?;
    let value: String = connection
        .query_row("SELECT value FROM ItemTable WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()
        .with_context(|| format!("Failed to query Cursor state at {}", db_path.display()))?
        .unwrap_or_default();
    let value = value.trim().to_string();
    if value.is_empty() {
        anyhow::bail!("Key '{}' not found or empty in {}", key, db_path.display());
    }
    Ok(value)
}

/// Load Cursor API key. Checks in order:
/// 1. `CURSOR_API_KEY` env var
/// 2. Saved key in `~/.config/jcode/cursor.env`
pub fn load_api_key() -> Result<String> {
    if let Ok(key) = jcode_env::var("CURSOR_API_KEY") {
        let trimmed = jcode_provider_env::sanitize_secret_value(&key);
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }

    let file_path = config_file_path()?;
    if file_path.exists() {
        crate::storage::harden_secret_file_permissions(&file_path);
        let content = std::fs::read_to_string(&file_path)
            .with_context(|| format!("Failed to read {}", file_path.display()))?;
        for line in content.lines() {
            let line = line.trim();
            if let Some(key) = line.strip_prefix("CURSOR_API_KEY=") {
                let key = jcode_provider_env::sanitize_secret_value(key);
                if !key.is_empty() {
                    return Ok(key.to_string());
                }
            }
        }
    }

    anyhow::bail!(
        "Cursor API key not found. Set CURSOR_API_KEY env var, \
         or run `/login cursor` to configure."
    )
}

/// Save a Cursor API key to `~/.config/jcode/cursor.env`.
pub fn save_api_key(key: &str) -> Result<()> {
    let file_path = config_file_path()?;
    crate::storage::upsert_env_file_value(&file_path, "CURSOR_API_KEY", Some(key))?;
    // File only (#1386): `load_api_key` falls back to this file, and a process
    // env copy would shadow later edits and leak into child processes.
    Ok(())
}

/// Remove the saved Cursor API key from `~/.config/jcode/cursor.env` and the
/// current process environment.
pub fn clear_api_key() -> Result<()> {
    let file_path = config_file_path()?;
    crate::storage::upsert_env_file_value(&file_path, "CURSOR_API_KEY", None)?;

    crate::env::remove_var("CURSOR_API_KEY");
    Ok(())
}

fn config_file_path() -> Result<PathBuf> {
    let config_dir = crate::storage::app_config_dir()?;
    Ok(config_dir.join("cursor.env"))
}

/// Resolve Cursor CLI/device-login auth file path.
pub fn cursor_auth_file_path() -> Result<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        // Keep private SDK/test instances private on Windows too. Without this
        // branch, APPDATA points at the real user profile even when JCODE_HOME
        // is set, unlike every other external credential lookup.
        if jcode_env::var_os("JCODE_HOME").is_some() {
            return crate::storage::user_home_path("AppData/Roaming/Cursor/auth.json")
                .context("No home directory found for Cursor auth.json");
        }
        let appdata = jcode_env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| crate::storage::user_home_path("AppData/Roaming").ok())
            .ok_or_else(|| anyhow::anyhow!("No APPDATA directory found"))?;
        return Ok(appdata.join("Cursor").join("auth.json"));
    }

    #[cfg(target_os = "macos")]
    {
        crate::storage::user_home_path(".cursor/auth.json")
            .context("No home directory found for Cursor auth.json")
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        // Honor JCODE_HOME isolation (used by the onboarding sandbox and tests)
        // the same way every other external-CLI auth detector does. Without this,
        // Cursor would leak the real `~/.config/cursor/auth.json` into a sandbox
        // while Codex/Claude/Gemini/Copilot correctly look under
        // `$JCODE_HOME/external/...`, so a fresh-install sandbox would show only
        // Cursor as importable.
        if jcode_env::var_os("JCODE_HOME").is_some() {
            return crate::storage::user_home_path(".config/cursor/auth.json")
                .context("No home directory found for Cursor auth.json");
        }

        let config_dir =
            jcode_env::config_dir().ok_or_else(|| anyhow::anyhow!("No config directory found"))?;
        Ok(config_dir.join("cursor").join("auth.json"))
    }
}

/// Load direct Cursor tokens from env or Cursor's auth.json.
pub(crate) fn load_access_token_from_env_or_file() -> Result<CursorDirectTokens> {
    if let Some(access_token) = jcode_env::var("CURSOR_ACCESS_TOKEN")
        .ok()
        .and_then(|raw| non_empty(&raw))
    {
        return Ok(CursorDirectTokens {
            access_token,
            refresh_token: jcode_env::var("CURSOR_REFRESH_TOKEN")
                .ok()
                .and_then(|raw| non_empty(&raw)),
            source: "env",
        });
    }

    if let Some(login) = load_login() {
        return Ok(CursorDirectTokens {
            access_token: login.access_token.trim().to_string(),
            refresh_token: login.refresh_token.map(|t| t.trim().to_string()),
            source: CURSOR_LOGIN_SOURCE,
        });
    }

    let file_path = cursor_auth_file_path()?;
    if auth_file_trusted(&file_path)
        && let Some(tokens) = read_auth_file_tokens(&file_path)?
    {
        return Ok(tokens);
    }

    anyhow::bail!(
        "Cursor direct access token not found. Set CURSOR_ACCESS_TOKEN, log in with Cursor, or configure CURSOR_API_KEY."
    )
}

/// Resolve the best available direct-auth credentials for Cursor's native API.
pub async fn resolve_direct_tokens(client: &Client) -> Result<CursorDirectTokens> {
    // Remember why an existing login could not be used so the final error
    // explains it instead of a misleading "API key not found".
    let mut login_failure: Option<String> = None;
    if let Ok(tokens) = load_access_token_from_env_or_file() {
        if !token_is_expiring_soon(&tokens.access_token) {
            return Ok(tokens);
        }
        match tokens.refresh_token.as_deref() {
            Some(refresh_token) => match refresh_direct_access_token(client, refresh_token).await {
                Ok(refreshed) => {
                    let refreshed = CursorDirectTokens {
                        source: tokens.source,
                        ..refreshed
                    };
                    persist_refreshed_login(&refreshed);
                    return Ok(refreshed);
                }
                Err(err) => login_failure = Some(format!("{err:#}")),
            },
            None => {
                login_failure = Some("access token expired and no refresh token is saved".into())
            }
        }
    }

    if vscdb_trusted()
        && let Ok(access_token) = read_vscdb_token()
    {
        let refresh_token = read_vscdb_refresh_token().ok();
        if !token_is_expiring_soon(&access_token) {
            return Ok(CursorDirectTokens {
                access_token,
                refresh_token,
                source: "cursor_vscdb",
            });
        }
        if let Some(refresh_token) = refresh_token.as_deref()
            && let Ok(refreshed) = refresh_direct_access_token(client, refresh_token).await
        {
            return Ok(CursorDirectTokens {
                source: "cursor_vscdb",
                ..refreshed
            });
        }
    }

    let api_key = match load_api_key() {
        Ok(key) => key,
        Err(err) => match login_failure {
            Some(reason) => anyhow::bail!(
                "Cursor login expired ({reason}). Run `cursor-agent login` or `/login cursor`."
            ),
            None => return Err(err),
        },
    };
    let exchanged = exchange_api_key_for_tokens(client, &api_key).await?;
    Ok(CursorDirectTokens {
        source: "cursor_api_key",
        ..exchanged
    })
}

/// Force-refresh a resolved Cursor token set, preserving the original source label.
pub async fn refresh_resolved_tokens(
    client: &Client,
    tokens: &CursorDirectTokens,
) -> Result<CursorDirectTokens> {
    let refresh_token = tokens
        .refresh_token
        .as_deref()
        .context("Cursor token was rejected and no refresh token is available")?;
    let mut refreshed = refresh_direct_access_token(client, refresh_token).await?;
    refreshed.source = tokens.source;
    persist_refreshed_login(&refreshed);
    if tokens.source == "cursor_auth_file"
        && let Err(err) = save_auth_file_tokens(&refreshed)
    {
        crate::logging::warn(&format!(
            "Could not persist refreshed Cursor tokens: {err:#}"
        ));
    }
    Ok(refreshed)
}

/// jcode's own login keeps its refreshed tokens; Cursor's files are never touched here.
fn persist_refreshed_login(tokens: &CursorDirectTokens) {
    if tokens.source == CURSOR_LOGIN_SOURCE
        && let Err(err) = login::update_login_tokens(tokens)
    {
        crate::logging::warn(&format!(
            "Could not persist refreshed Cursor login: {err:#}"
        ));
    }
}

fn save_auth_file_tokens(tokens: &CursorDirectTokens) -> Result<()> {
    let file_path = cursor_auth_file_path()?;
    if !auth_file_trusted(&file_path) {
        return Ok(());
    }
    let file_path = crate::storage::validate_external_auth_file(&file_path)?;
    let existing = std::fs::read(&file_path)
        .with_context(|| format!("Failed to read {}", file_path.display()))?;
    let merged = merge_auth_file_tokens(&existing, tokens)?;
    // Same-directory temp file + rename so Cursor never sees a torn file; the
    // original mode is kept (the new file would otherwise get the umask default).
    let temporary = file_path.with_extension(format!("json.tmp-{}", std::process::id()));
    let result = (|| -> Result<()> {
        std::fs::write(&temporary, merged)?;
        std::fs::set_permissions(&temporary, std::fs::metadata(&file_path)?.permissions())?;
        std::fs::rename(&temporary, &file_path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.with_context(|| format!("Failed to update {}", file_path.display()))
}

/// Set the refreshed tokens in Cursor's `auth.json`, leaving every other key as
/// the Cursor app wrote it. Refuses to rewrite a file that is not a JSON object.
fn merge_auth_file_tokens(existing: &[u8], tokens: &CursorDirectTokens) -> Result<Vec<u8>> {
    let serde_json::Value::Object(mut object) = serde_json::from_slice(existing)
        .context("Cursor auth file is not valid JSON; refusing to overwrite it")?
    else {
        anyhow::bail!("Cursor auth file is not a JSON object; refusing to overwrite it");
    };
    object.insert(
        "accessToken".into(),
        serde_json::Value::String(tokens.access_token.clone()),
    );
    if let Some(refresh) = &tokens.refresh_token {
        object.insert(
            "refreshToken".into(),
            serde_json::Value::String(refresh.clone()),
        );
    }
    let mut out = serde_json::to_vec_pretty(&object)?;
    out.push(b'\n');
    Ok(out)
}

/// The sign-in of the local Cursor app (its `state.vscdb`, else the Cursor CLI's
/// `auth.json`), read-only. The error says exactly what is missing.
pub(super) fn read_local_app_login() -> Result<(CursorDirectTokens, Option<String>)> {
    let vscdb = cursor_vscdb_paths().into_iter().find(|path| path.exists());
    if let Some(path) = &vscdb {
        let path = crate::storage::validate_external_auth_file(path)?;
        if let Ok(access_token) = read_vscdb_key(&path, "cursorAuth/accessToken") {
            let refresh_token = read_vscdb_key(&path, "cursorAuth/refreshToken").ok();
            let email = read_vscdb_key(&path, "cursorAuth/cachedEmail").ok();
            return Ok((
                CursorDirectTokens {
                    access_token,
                    refresh_token,
                    source: "cursor_vscdb",
                },
                email,
            ));
        }
    }
    let auth_file = cursor_auth_file_path()?;
    if auth_file.exists()
        && let Some(tokens) = read_auth_file_tokens(&auth_file)?
    {
        return Ok((tokens, None));
    }
    match vscdb {
        Some(path) => anyhow::bail!(
            "Cursor is installed but not signed in: no sign-in in {}. Sign in to Cursor, or run `jcode login --provider cursor` for a browser login.",
            path.display()
        ),
        None => anyhow::bail!(
            "Cursor is not installed or has never been signed in on this machine: no state.vscdb at {} and no Cursor CLI login at {}. Run `jcode login --provider cursor` for a browser login.",
            cursor_vscdb_paths()
                .first()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            auth_file.display()
        ),
    }
}

pub fn error_indicates_not_logged_in(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}").to_ascii_lowercase();
    text.contains("error_not_logged_in")
        || text.contains("unauthenticated")
        || text.contains("actionrequired\":\"login")
        || text.contains("action required: login")
}

/// Build the `x-session-id` header expected by Cursor's native API.
pub fn session_id_for_access_token(access_token: &str) -> String {
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, access_token.as_bytes()).to_string()
}

async fn refresh_direct_access_token(
    client: &Client,
    refresh_token: &str,
) -> Result<CursorDirectTokens> {
    let result: Result<CursorDirectTokens> = async {
        let request = CursorRefreshRequest {
            grant_type: "refresh_token",
            client_id: CURSOR_OAUTH_CLIENT_ID,
            refresh_token,
        };

        let response = client
            .post(format!("{CURSOR_API_BASE}/oauth/token"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(&request)
            .send()
            .await
            .context("Failed to refresh Cursor access token")?;

        let response = ensure_success(response, "Cursor access token refresh").await?;

        let parsed: CursorRefreshResponse = response
            .json()
            .await
            .context("Failed to decode Cursor token refresh response")?;
        if parsed.should_logout || parsed.access_token.trim().is_empty() {
            anyhow::bail!(
                "Cursor refresh token was rejected; Cursor requested logout/login. Re-run Cursor login, then retry auth-test."
            );
        }
        Ok(CursorDirectTokens {
            access_token: parsed.access_token,
            refresh_token: parsed
                .refresh_token
                .or_else(|| Some(refresh_token.to_string())),
            source: "cursor_refresh",
        })
    }
    .await;

    // Shared recorder: a permanently rejected refresh token becomes terminal
    // so background sweeps stop retrying it; transient failures stay retryable.
    crate::auth::refresh_state::record_refresh_outcome("cursor", refresh_token, &result);

    result
}

/// The response itself, or an error carrying the HTTP status and body.
async fn ensure_success(response: reqwest::Response, what: &str) -> Result<reqwest::Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    let body = crate::util::http_error_body(response, "HTTP error").await;
    anyhow::bail!("{what} failed ({status}): {}", body.trim());
}

async fn exchange_api_key_for_tokens(client: &Client, api_key: &str) -> Result<CursorDirectTokens> {
    let response = client
        .post(format!("{CURSOR_API_BASE}/auth/exchange_user_api_key"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .bearer_auth(api_key)
        .body("{}")
        .send()
        .await
        .context("Failed to exchange Cursor API key for access token")?;

    let response = ensure_success(response, "Cursor API key exchange").await?;

    let parsed: CursorApiKeyExchangeResponse = response
        .json()
        .await
        .context("Failed to decode Cursor API key exchange response")?;
    Ok(CursorDirectTokens {
        access_token: parsed.access_token,
        refresh_token: parsed.refresh_token,
        source: "cursor_api_key",
    })
}

/// True when a Cursor JWT access token has already expired.
pub fn access_token_is_expired(token: &str) -> bool {
    let Some(exp) = token_expiry_epoch_secs(token) else {
        return false;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    exp <= now
}

pub(crate) fn token_is_expiring_soon(token: &str) -> bool {
    let Some(exp) = token_expiry_epoch_secs(token) else {
        return false;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    exp <= now.saturating_add(60)
}

fn token_expiry_epoch_secs(token: &str) -> Option<u64> {
    let payload = token.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice::<JwtClaims>(&decoded).ok()?.exp
}

#[cfg(test)]
#[path = "../tests/cursor_tests.rs"]
mod tests;
