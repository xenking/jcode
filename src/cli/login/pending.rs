use super::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "provider", rename_all = "snake_case")]
pub(super) enum PendingScriptableLogin {
    Claude {
        account_label: String,
        /// The person picked `account_label`, so it may be renewed when the
        /// login's identity cannot be checked.
        #[serde(default)]
        named: bool,
        verifier: String,
        redirect_uri: String,
    },
    Openai {
        account_label: String,
        /// The person picked `account_label`, so it may be renewed when the
        /// login's identity cannot be checked.
        #[serde(default)]
        named: bool,
        verifier: String,
        state: String,
        redirect_uri: String,
    },
    /// Device-code login (`--device-code`): no callback URL, resume with `--complete`.
    OpenaiDevice {
        account_label: String,
        /// The person picked `account_label`, so it may be renewed when the
        /// login's identity cannot be checked.
        #[serde(default)]
        named: bool,
        device: auth::oauth::OpenAiDeviceCode,
    },
    Gemini {
        verifier: String,
        redirect_uri: String,
    },
    Antigravity {
        verifier: String,
        state: String,
        redirect_uri: String,
    },
    Google {
        verifier: String,
        state: String,
        redirect_uri: String,
        tier: auth::google::GmailAccessTier,
        /// Missing in pending files written by older builds, which only
        /// requested Gmail.
        #[serde(default = "default_pending_google_services")]
        services: Vec<auth::google::GoogleService>,
    },
    Copilot {
        device_code: String,
        user_code: String,
        verification_uri: String,
        interval: u64,
    },
    /// Cursor browser login: no callback, resume with `--complete`.
    Cursor {
        account_label: Option<String>,
        challenge: auth::cursor::login::CursorLoginChallenge,
    },
    MuseSubscription {
        device_code: String,
        user_code: String,
        verification_uri: String,
        interval: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PendingScriptableLoginRecord {
    pub(super) expires_at_ms: i64,
    pub(super) login: PendingScriptableLogin,
}

impl PendingScriptableLogin {
    fn key(&self) -> &'static str {
        match self {
            Self::Claude { .. } => "claude",
            Self::Openai { .. } => "openai",
            Self::OpenaiDevice { .. } => "openai",
            Self::Gemini { .. } => "gemini",
            Self::Antigravity { .. } => "antigravity",
            Self::Google { .. } => "google",
            Self::Copilot { .. } => "copilot",
            Self::Cursor { .. } => "cursor",
            Self::MuseSubscription { .. } => "muse-subscription",
        }
    }

    pub(super) fn pending_path(&self, flow_id: Option<&str>) -> Result<PathBuf> {
        pending_login_path(self.key(), flow_id)
    }

    pub(super) fn default_expires_at_ms(&self) -> i64 {
        current_time_ms() + 30 * 60 * 1000
    }
}

pub(super) fn pending_login_path(key: &str, flow_id: Option<&str>) -> Result<PathBuf> {
    pending_login_path_in(&pending_login_dir()?, key, flow_id)
}

pub(super) fn pending_login_path_in(
    dir: &Path,
    key: &str,
    flow_id: Option<&str>,
) -> Result<PathBuf> {
    anyhow::ensure!(
        matches!(
            key,
            "claude"
                | "openai"
                | "gemini"
                | "antigravity"
                | "google"
                | "copilot"
                | "cursor"
                | "muse-subscription"
        ),
        "Unsupported scriptable login provider."
    );
    let dir = match flow_id {
        Some(flow_id) => {
            parse_login_flow_id(flow_id).map_err(anyhow::Error::msg)?;
            dir.join("flows").join(flow_id)
        }
        None => dir.to_path_buf(),
    };
    Ok(dir.join(format!("{key}.json")))
}

pub(super) fn cancel_scriptable_login(
    provider: LoginProviderDescriptor,
    options: &LoginOptions,
) -> Result<()> {
    let flow_id = options
        .flow_id
        .as_deref()
        .context("--cancel requires --flow-id.")?;
    let key = match provider.target {
        LoginProviderTarget::Claude => "claude",
        LoginProviderTarget::OpenAi => "openai",
        LoginProviderTarget::Gemini => "gemini",
        LoginProviderTarget::Antigravity => "antigravity",
        LoginProviderTarget::Google => "google",
        LoginProviderTarget::Copilot => "copilot",
        LoginProviderTarget::Cursor => "cursor",
        LoginProviderTarget::OpenAiCompatible(profile)
            if profile.id == crate::provider_catalog::MUSE_SUBSCRIPTION_PROFILE.id =>
        {
            "muse-subscription"
        }
        _ => anyhow::bail!("This provider does not support scriptable login cancellation."),
    };
    let path = pending_login_path(key, Some(flow_id))?;
    cancel_scoped_pending_login(&path)?;
    if options.json {
        println!(
            "{}",
            serde_json::json!({
                "status": "cancelled", "provider": provider.id, "flow_id": flow_id
            })
        );
    } else {
        eprintln!("Cancelled pending {} login flow {}.", provider.id, flow_id);
    }
    Ok(())
}

fn cancel_pending_login(path: &Path) -> Result<()> {
    // Do not sweep expired files or touch credential stores during cancellation.
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Failed to cancel pending login flow"),
    }
}

const CANCELLED_FLOW_TTL_MS: i64 = 30 * 60 * 1000;

pub(super) fn lock_pending_login(path: &Path) -> Result<std::fs::File> {
    let parent = path.parent().context("Pending login path has no parent")?;
    crate::storage::ensure_dir(parent)?;
    let lock_path = path.with_extension("lock");
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(&lock_path)
        .context("Failed to open pending login lock")?;
    crate::storage::harden_secret_file_permissions(&lock_path);
    file.lock().context("Failed to lock pending login flow")?;
    // Keep the lock inode stable. Removing it could split simultaneous waiters.
    Ok(file)
}

fn check_cancellation_marker(path: &Path) -> Result<()> {
    let marker = path.with_extension("cancelled");
    match std::fs::read_to_string(&marker) {
        Ok(data) => {
            let expires_at_ms: i64 =
                serde_json::from_str(&data).context("Invalid pending login cancellation marker")?;
            if expires_at_ms > current_time_ms() {
                anyhow::bail!("This login flow was cancelled. Start a new login.");
            }
            std::fs::remove_file(&marker).context("Failed to expire login cancellation marker")?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Failed to read login cancellation marker"),
    }
}

pub(super) fn confirm_live_muse_subscription_flow(
    path: &Path,
    expected_device_code: &str,
) -> Result<()> {
    check_cancellation_marker(path)?;
    if !path.exists() {
        anyhow::bail!("This login flow was cancelled. Start a new login.");
    }
    let login = load_pending_login(path, "muse-subscription")
        .map_err(|_| anyhow::anyhow!("This login flow was cancelled. Start a new login."))?;
    match login {
        PendingScriptableLogin::MuseSubscription { device_code, .. }
            if device_code == expected_device_code =>
        {
            Ok(())
        }
        _ => anyhow::bail!("This login flow was cancelled. Start a new login."),
    }
}

pub(super) fn persist_pending_login(
    path: &Path,
    record: &PendingScriptableLoginRecord,
    scoped: bool,
) -> Result<()> {
    if !scoped {
        return crate::storage::write_json_secret(path, record);
    }
    let _lock = lock_pending_login(path)?;
    check_cancellation_marker(path)?;
    anyhow::ensure!(
        record.expires_at_ms > current_time_ms(),
        "Pending login flow expired before it could be saved."
    );
    crate::storage::write_json_secret(path, record)
}

pub(super) fn cancel_scoped_pending_login(path: &Path) -> Result<()> {
    let _lock = lock_pending_login(path)?;
    // No secret data: the marker only fences late begin writers for the flow TTL.
    // Cancellation intentionally does not roll back credentials already exchanged.
    crate::storage::write_json_secret(
        &path.with_extension("cancelled"),
        &(current_time_ms() + CANCELLED_FLOW_TTL_MS),
    )?;
    cancel_pending_login(path)
}

fn pending_login_dir() -> Result<PathBuf> {
    Ok(crate::storage::jcode_dir()?.join("pending-login"))
}

pub(super) fn load_pending_login(path: &Path, provider: &str) -> Result<PendingScriptableLogin> {
    check_cancellation_marker(path)?;
    if !path.exists() {
        anyhow::bail!(
            "No pending {} login state found. Run `jcode login --provider {} --print-auth-url` first.",
            provider,
            provider
        );
    }
    crate::storage::harden_secret_file_permissions(path);
    let data = std::fs::read_to_string(path).with_context(|| {
        format!(
            "Failed to read pending {} login state from {}",
            provider,
            path.display()
        )
    })?;
    if let Ok(record) = serde_json::from_str::<PendingScriptableLoginRecord>(&data) {
        if record.expires_at_ms <= current_time_ms() {
            clear_pending_login(path);
            anyhow::bail!(
                "Pending {} login state expired. Run `jcode login --provider {} --print-auth-url` again.",
                provider,
                provider
            );
        }
        cleanup_stale_pending_login_files()?;
        return Ok(record.login);
    }
    let login = serde_json::from_str::<PendingScriptableLogin>(&data).with_context(|| {
        format!(
            "Failed to load pending {} login state from {}",
            provider,
            path.display()
        )
    })?;
    cleanup_stale_pending_login_files()?;
    Ok(login)
}

pub(super) fn clear_pending_login(path: &Path) {
    if let Err(error) = cancel_pending_login(path) {
        crate::logging::warn(&format!("Could not clear pending login state: {error:#}"));
    }
}

pub(super) fn cleanup_stale_pending_login_files() -> Result<()> {
    let dir = pending_login_dir()?;
    if !dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(&dir)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                crate::logging::debug(&format!("Cannot inspect pending login entry: {error}"));
                continue;
            }
        };
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let data = match std::fs::read_to_string(&path) {
            Ok(data) => data,
            Err(error) => {
                crate::logging::debug(&format!("Cannot read pending login state: {error}"));
                continue;
            }
        };
        let Ok(record) = serde_json::from_str::<PendingScriptableLoginRecord>(&data) else {
            continue;
        };
        if record.expires_at_ms <= current_time_ms() {
            clear_pending_login(&path);
        }
    }
    Ok(())
}

pub(super) fn current_time_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
