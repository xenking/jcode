//! Logging infrastructure for jcode
//!
//! Logs to `~/.jcode/logs/jcode-YYYY-MM-DD.log`. Follow it with `tail -F`.
//! Rolls rolling by local date or at 64 MiB per segment.
//! Retains up to seven calendar dates within a 256 MiB budget for Jcode log
//! files. Concurrent appenders refresh their file handles on the write path,
//! so brief overshoot is possible without waking an idle process.
//!
//! Supports thread-local context for server, session, provider, and model info.
#![deny(unsafe_code)]

mod log_file;
pub mod redact;
pub mod watchdog;

use chrono::{DateTime, Local};
use jcode_core::util::truncate_str;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

static LOGGER: Mutex<Option<Logger>> = Mutex::new(None);
static CLEANUP_STARTED: AtomicBool = AtomicBool::new(false);
static TASK_LOG_CONTEXTS: OnceLock<Mutex<HashMap<String, TaskLogContext>>> = OnceLock::new();
static RATE_LIMITS: OnceLock<Mutex<HashMap<String, RateLimitState>>> = OnceLock::new();

const MAX_RECORD_BYTES: usize = 64 * 1024;
const TRUNCATED: &str = "… [truncated]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
    Debug,
}

impl LogLevel {
    fn as_str(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
            Self::Debug => "DEBUG",
        }
    }

    pub fn is_enabled(self) -> bool {
        !matches!(self, Self::Debug) || jcode_env::var("JCODE_TRACE").is_ok()
    }
}

#[derive(Clone, Copy, Debug)]
struct RateLimitState {
    last_emit: Instant,
    suppressed: u64,
}

/// Thread-local logging context
#[derive(Default, Clone)]
pub struct LogContext {
    pub server: Option<String>,
    pub session: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
}

thread_local! {
    static LOG_CONTEXT: RefCell<LogContext> = RefCell::new(LogContext::default());
}

/// Update just the session in the current context
pub fn set_session(session: &str) {
    if with_task_context_mut(|ctx| {
        ctx.session = Some(session.to_string());
    }) {
        return;
    }

    LOG_CONTEXT.with(|c| {
        c.borrow_mut().session = Some(session.to_string());
    });
}

/// Update just the server in the current context
pub fn set_server(server: &str) {
    if with_task_context_mut(|ctx| {
        ctx.server = Some(server.to_string());
    }) {
        return;
    }

    LOG_CONTEXT.with(|c| {
        c.borrow_mut().server = Some(server.to_string());
    });
}

/// Update provider and model in the current context
pub fn set_provider_info(provider: &str, model: &str) {
    if with_task_context_mut(|ctx| {
        ctx.provider = Some(provider.to_string());
        ctx.model = Some(model.to_string());
    }) {
        return;
    }

    LOG_CONTEXT.with(|c| {
        let mut ctx = c.borrow_mut();
        ctx.provider = Some(provider.to_string());
        ctx.model = Some(model.to_string());
    });
}

/// Get the current context as a prefix string
fn context_prefix() -> String {
    with_task_context(context_prefix_for)
        .unwrap_or_else(|| LOG_CONTEXT.with(|c| context_prefix_for(&c.borrow())))
}

fn current_task_id() -> Option<String> {
    tokio::task::try_id().map(|id| id.to_string())
}

fn with_task_context_mut(update: impl FnOnce(&mut LogContext)) -> bool {
    let Some(task_id) = current_task_id() else {
        return false;
    };

    let store = TASK_LOG_CONTEXTS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut contexts) = store.lock() {
        if contexts.len() >= MAX_TASK_LOG_CONTEXTS && !contexts.contains_key(&task_id) {
            evict_stale_task_contexts(&mut contexts);
        }
        let entry = contexts.entry(task_id).or_insert_with(|| TaskLogContext {
            context: LogContext::default(),
            last_used: Instant::now(),
        });
        entry.last_used = Instant::now();
        update(&mut entry.context);
        true
    } else {
        false
    }
}

/// Per-task log contexts are keyed by tokio task id. Task ids are never
/// reused and nothing observes task exit, so every finished turn task used to
/// leave its context behind for the server's lifetime. Bound the map and drop
/// the least recently used half when it fills.
const MAX_TASK_LOG_CONTEXTS: usize = 1024;

struct TaskLogContext {
    context: LogContext,
    last_used: Instant,
}

fn evict_stale_task_contexts(contexts: &mut HashMap<String, TaskLogContext>) {
    let mut ages: Vec<Instant> = contexts.values().map(|entry| entry.last_used).collect();
    ages.sort_unstable();
    let cutoff = ages[ages.len() / 2];
    contexts.retain(|_, entry| entry.last_used > cutoff);
}

fn with_task_context<T>(read: impl FnOnce(&LogContext) -> T) -> Option<T> {
    let task_id = current_task_id()?;
    let store = TASK_LOG_CONTEXTS.get()?;
    let Ok(mut contexts) = store.lock() else {
        // Match the writer's thread-local fallback. Logging a poisoned
        // context lock here would recurse into the same lookup.
        return None;
    };
    let entry = contexts.get_mut(&task_id)?;
    entry.last_used = Instant::now();
    Some(read(&entry.context))
}

/// Snapshot the current logging context for diagnostics that need stable,
/// session-scoped in-memory keys in addition to the rendered log prefix.
pub fn current_context_snapshot() -> LogContext {
    with_task_context(Clone::clone).unwrap_or_else(|| LOG_CONTEXT.with(|c| c.borrow().clone()))
}

fn context_prefix_for(ctx: &LogContext) -> String {
    const FIELD_BYTES: usize = 1024;
    let mut parts = Vec::new();

    if let Some(ref server) = ctx.server {
        parts.push(format!("srv:{}", truncate_str(server, FIELD_BYTES)));
    }
    if let Some(ref session) = ctx.session {
        parts.push(format!("ses:{}", truncate_str(session, 20)));
    }
    if let Some(ref provider) = ctx.provider {
        parts.push(format!("prv:{}", truncate_str(provider, FIELD_BYTES)));
    }
    if let Some(ref model) = ctx.model {
        let model = truncate_str(model, FIELD_BYTES);
        let short = model.split('-').next().unwrap_or(model);
        parts.push(format!("mod:{}", short));
    }

    if parts.is_empty() {
        String::new()
    } else {
        format!("[{}] ", parts.join("|"))
    }
}

pub struct Logger {
    file: log_file::LogFile,
}

fn log_dir() -> Option<PathBuf> {
    jcode_storage::logs_dir().ok()
}

impl Logger {
    fn new() -> Option<Self> {
        let log_dir = std::path::absolute(log_dir()?).ok()?;
        jcode_storage::ensure_dir(&log_dir).ok()?;

        Self::open(log_dir, Local::now()).ok()
    }

    fn open(dir: PathBuf, now: DateTime<Local>) -> std::io::Result<Self> {
        Ok(Self {
            file: log_file::LogFile::open(dir, now.date_naive())?,
        })
    }

    fn write(&mut self, level: &str, message: &str) {
        self.write_at(Local::now(), level, message);
    }

    fn write_at(&mut self, now: DateTime<Local>, level: &str, message: &str) {
        let timestamp = now.format("%Y-%m-%d %H:%M:%S%.3f");
        let mut line = format!("[{timestamp}] [{level}] {}", context_prefix());
        let available = MAX_RECORD_BYTES - line.len() - 1;
        if message.len() > available {
            line.push_str(truncate_str(message, available - TRUNCATED.len()));
            line.push_str(TRUNCATED);
        } else {
            line.push_str(message);
        }
        line.push('\n');
        if let Err(err) = self.file.append(now, line.as_bytes()) {
            eprintln!("jcode logger write failed: {err}");
        }
    }
}

/// Initialize the logger (call once at startup)
pub fn init() {
    let mut guard = match LOGGER.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if guard.is_none() {
        *guard = Logger::new();
    }
    drop(guard);

    watchdog::start();

    if !CLEANUP_STARTED.swap(true, Ordering::SeqCst) {
        std::thread::Builder::new()
            .name("jcode-log-cleanup".to_string())
            .spawn(cleanup_old_logs)
            .ok();
    }
}

/// Log an info message
#[expect(
    clippy::collapsible_if,
    reason = "Logger lock + optional logger branching is intentionally straightforward"
)]
pub fn info(message: &str) {
    if let Ok(mut guard) = LOGGER.lock() {
        if let Some(logger) = guard.as_mut() {
            logger.write("INFO", message);
        }
    }
}

/// Log an error message
#[expect(
    clippy::collapsible_if,
    reason = "Logger lock + optional logger branching is intentionally straightforward"
)]
pub fn error(message: &str) {
    if let Ok(mut guard) = LOGGER.lock() {
        if let Some(logger) = guard.as_mut() {
            logger.write("ERROR", message);
        }
    }
}

/// Log a warning message
#[expect(
    clippy::collapsible_if,
    reason = "Logger lock + optional logger branching is intentionally straightforward"
)]
pub fn warn(message: &str) {
    if let Ok(mut guard) = LOGGER.lock() {
        if let Some(logger) = guard.as_mut() {
            logger.write("WARN", message);
        }
    }
}

/// Truncate a value for inclusion in a log line, appending an ellipsis marker
/// with the original length when cut. Char-boundary safe. Use this for
/// payload-bearing values (event debug dumps, request bodies) so a routine
/// warning cannot flood the log with a multi-kilobyte line.
pub fn truncate_for_log(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let truncated: String = value.chars().take(max_chars).collect();
    format!("{}… [{} chars total]", truncated, value.chars().count())
}

/// Log a debug message (only if JCODE_TRACE is set)
#[expect(
    clippy::collapsible_if,
    reason = "Debug logging keeps env gating and logger access explicit"
)]
pub fn debug(message: &str) {
    if jcode_env::var("JCODE_TRACE").is_ok() {
        if let Ok(mut guard) = LOGGER.lock() {
            if let Some(logger) = guard.as_mut() {
                logger.write("DEBUG", message);
            }
        }
    }
}

/// Construct a debug message only when trace logging is enabled.
pub fn debug_lazy(message: impl FnOnce() -> String) {
    if LogLevel::Debug.is_enabled() {
        write_level(LogLevel::Debug, &message());
    }
}

pub fn event_info<K, V, I>(event_name: &str, fields: I)
where
    K: AsRef<str>,
    V: ToString,
    I: IntoIterator<Item = (K, V)>,
{
    event(LogLevel::Info, event_name, fields);
}

pub fn event_warn<K, V, I>(event_name: &str, fields: I)
where
    K: AsRef<str>,
    V: ToString,
    I: IntoIterator<Item = (K, V)>,
{
    event(LogLevel::Warn, event_name, fields);
}

pub fn event_error<K, V, I>(event_name: &str, fields: I)
where
    K: AsRef<str>,
    V: ToString,
    I: IntoIterator<Item = (K, V)>,
{
    event(LogLevel::Error, event_name, fields);
}

pub fn event_debug<K, V, I>(event_name: &str, fields: I)
where
    K: AsRef<str>,
    V: ToString,
    I: IntoIterator<Item = (K, V)>,
{
    event(LogLevel::Debug, event_name, fields);
}

pub fn event<K, V, I>(level: LogLevel, event: &str, fields: I)
where
    K: AsRef<str>,
    V: ToString,
    I: IntoIterator<Item = (K, V)>,
{
    if !level.is_enabled() {
        return;
    }
    write_level(level, &format_structured_event(event, fields));
}

pub fn event_rate_limited<K, V, I>(
    level: LogLevel,
    rate_key: &str,
    min_interval: Duration,
    event: &str,
    fields: I,
) where
    K: AsRef<str>,
    V: ToString,
    I: IntoIterator<Item = (K, V)>,
{
    if !level.is_enabled() {
        return;
    }

    let now = Instant::now();
    let store = RATE_LIMITS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut suppressed = 0;
    let should_emit = match store.lock() {
        Ok(mut guard) => match guard.get_mut(rate_key) {
            Some(state) if now.duration_since(state.last_emit) < min_interval => {
                state.suppressed = state.suppressed.saturating_add(1);
                false
            }
            Some(state) => {
                suppressed = state.suppressed;
                state.suppressed = 0;
                state.last_emit = now;
                true
            }
            None => {
                guard.insert(
                    rate_key.to_string(),
                    RateLimitState {
                        last_emit: now,
                        suppressed: 0,
                    },
                );
                true
            }
        },
        Err(_) => true,
    };

    if !should_emit {
        return;
    }

    let mut fields: Vec<(String, String)> = fields
        .into_iter()
        .map(|(key, value)| (key.as_ref().to_string(), value.to_string()))
        .collect();
    if suppressed > 0 {
        fields.push(("suppressed".to_string(), suppressed.to_string()));
    }
    write_level(level, &format_structured_event(event, fields));
}

fn write_level(level: LogLevel, message: &str) {
    if let Ok(mut guard) = LOGGER.lock()
        && let Some(logger) = guard.as_mut()
    {
        logger.write(level.as_str(), message);
    }
}

fn format_structured_event<K, V, I>(event: &str, fields: I) -> String
where
    K: AsRef<str>,
    V: ToString,
    I: IntoIterator<Item = (K, V)>,
{
    let event = sanitize_log_value(event);
    let mut ordered = BTreeMap::new();
    for (key, value) in fields {
        let raw_key = key.as_ref();
        let key = sanitize_log_key(raw_key);
        let value = redact_auth_field(raw_key, &value.to_string());
        ordered.insert(key, value);
    }

    if structured_json_enabled() {
        let mut object = serde_json::Map::new();
        object.insert("event".to_string(), serde_json::Value::String(event));
        for (key, value) in ordered {
            object.insert(key, serde_json::Value::String(value));
        }
        return format!("EVENT_JSON {}", serde_json::Value::Object(object));
    }

    let mut parts = Vec::with_capacity(ordered.len() + 1);
    parts.push(format!("event={}", format_log_field_value(&event)));
    parts.extend(
        ordered
            .into_iter()
            .map(|(key, value)| format!("{}={}", key, format_log_field_value(&value))),
    );
    format!("EVENT {}", parts.join(" "))
}

fn structured_json_enabled() -> bool {
    matches!(
        jcode_env::var("JCODE_LOG_JSON").as_deref(),
        Ok("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

fn sanitize_log_key(key: &str) -> String {
    let sanitized: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "field".to_string()
    } else {
        truncate(&sanitized, 80)
    }
}

fn format_log_field_value(value: &str) -> String {
    if value.is_empty()
        || value
            .chars()
            .any(|c| c.is_whitespace() || c == '=' || c == '"' || c == '\'')
    {
        serde_json::to_string(value).unwrap_or_else(|_| "\"<unserializable>\"".to_string())
    } else {
        value.to_string()
    }
}

/// Log a structured auth event with conservative redaction.
///
/// Callers should pass only non-secret metadata. This function still redacts any
/// field whose key looks credential-like so accidental tokens/keys do not land in
/// logs.
pub fn auth_event(event: &str, provider: &str, fields: &[(&str, &str)]) {
    let mut parts = vec![
        format!("event={}", sanitize_log_value(event)),
        format!("provider={}", sanitize_log_value(provider)),
    ];
    for (key, value) in fields {
        parts.push(format!(
            "{}={}",
            sanitize_log_value(key),
            redact_auth_field(key, value)
        ));
    }
    let msg = format!("AUTH {}", parts.join(" "));
    if let Ok(mut guard) = LOGGER.lock()
        && let Some(logger) = guard.as_mut()
    {
        logger.write("AUTH", &msg);
    }
}

/// Log a tool call
#[expect(
    clippy::collapsible_if,
    reason = "Logger lock + optional logger branching is intentionally straightforward"
)]
pub fn tool_call(name: &str, input: &str, output: &str) {
    let msg = format!(
        "TOOL[{}] input={} output={}",
        truncate_str(name, MAX_RECORD_BYTES),
        truncate(input, 200),
        truncate(output, 500)
    );
    if let Ok(mut guard) = LOGGER.lock() {
        if let Some(logger) = guard.as_mut() {
            logger.write("TOOL", &msg);
        }
    }
}

/// Log a crash/panic for auto-debug
#[expect(
    clippy::collapsible_if,
    reason = "Logger lock + optional logger branching is intentionally straightforward"
)]
pub fn crash(error: &str, context: &str) {
    let msg = format!(
        "CRASH: {} | Context: {}",
        truncate_str(error, MAX_RECORD_BYTES),
        truncate_str(context, MAX_RECORD_BYTES)
    );
    if let Ok(mut guard) = LOGGER.lock() {
        if let Some(logger) = guard.as_mut() {
            logger.write("CRASH", &msg);
        }
    }
}

/// Get the session ID from the current logging context (thread-local or task-local).
pub fn current_session() -> Option<String> {
    with_task_context(|ctx| ctx.session.clone())
        .unwrap_or_else(|| LOG_CONTEXT.with(|c| c.borrow().session.clone()))
}

/// Get path to today's log file
pub fn log_path() -> Option<PathBuf> {
    let log_dir = log_dir()?;
    Some(log_file::daily_path(&log_dir, Local::now().date_naive()))
}

/// Apply retention to the date-stamped Jcode logs, not unrelated log-dir data.
pub fn cleanup_old_logs() {
    if let Some(log_dir) = log_dir() {
        log_file::cleanup(&log_dir, Local::now().date_naive());
    }
}

fn truncate(s: &str, max_len: usize) -> String {
    if s.len() > max_len {
        format!("{}...", truncate_str(s, max_len))
    } else {
        s.to_string()
    }
}

fn redact_auth_field(key: &str, value: &str) -> String {
    let key = key.to_ascii_lowercase();
    if key.contains("token")
        || key.contains("secret")
        || key.contains("key")
        || key.contains("credential")
        || key.contains("callback")
        || key.contains("authorization")
        || key.contains("auth_code")
        || key.contains("oauth_code")
        || key.contains("code_verifier")
        || key.contains("code_challenge")
    {
        return "<redacted>".to_string();
    }
    sanitize_log_value(value)
}

fn sanitize_log_value(value: &str) -> String {
    let value = value.replace(['\n', '\r', '\t'], " ");
    let value = redact_url_queries(&value);
    truncate(&value, 160)
}

fn redact_url_queries(value: &str) -> String {
    value
        .split(' ')
        .map(|word| {
            if (word.starts_with("http://") || word.starts_with("https://")) && word.contains('?') {
                let (base, _) = word.split_once('?').unwrap_or((word, ""));
                format!("{}?<redacted>", base)
            } else {
                word.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicting_task_contexts_keeps_most_recent_half() {
        let base = Instant::now();
        let mut contexts: HashMap<String, TaskLogContext> = (0..10)
            .map(|i| {
                (
                    i.to_string(),
                    TaskLogContext {
                        context: LogContext::default(),
                        last_used: base + Duration::from_millis(i),
                    },
                )
            })
            .collect();
        evict_stale_task_contexts(&mut contexts);
        assert!(contexts.len() < 10 && !contexts.is_empty());
        assert!(contexts.contains_key("9"));
        assert!(!contexts.contains_key("0"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn finished_task_contexts_do_not_accumulate() {
        for i in 0..(MAX_TASK_LOG_CONTEXTS * 3) {
            tokio::spawn(async move { set_session(&format!("s{i}")) })
                .await
                .unwrap();
        }
        let len = TASK_LOG_CONTEXTS.get().unwrap().lock().unwrap().len();
        assert!(len <= MAX_TASK_LOG_CONTEXTS, "{len}");
    }

    #[test]
    fn auth_log_redacts_secret_like_fields() {
        assert_eq!(redact_auth_field("api_key", "sk-secret"), "<redacted>");
        assert_eq!(
            redact_auth_field("callback_url", "https://example.com/?code=secret"),
            "<redacted>"
        );
    }

    #[test]
    fn auth_log_sanitizes_urls_and_control_characters() {
        assert_eq!(
            sanitize_log_value("failed\nhttps://login.example.com/cb?code=secret&state=abc"),
            "failed https://login.example.com/cb?<redacted>"
        );
    }

    #[test]
    fn structured_event_orders_and_redacts_fields() {
        let line = format_structured_event(
            "server_request",
            vec![
                ("z", "last"),
                ("api_key", "sk-secret"),
                ("a field", "hello world"),
            ],
        );
        assert_eq!(
            line,
            "EVENT event=server_request a_field=\"hello world\" api_key=<redacted> z=last"
        );
    }

    #[test]
    fn structured_event_redacts_url_queries() {
        let line = format_structured_event(
            "callback",
            vec![("url", "https://example.test/cb?code=secret&state=abc")],
        );
        assert_eq!(
            line,
            "EVENT event=callback url=https://example.test/cb?<redacted>"
        );
    }

    #[test]
    fn structured_event_keeps_non_secret_code_fields() {
        let line = format_structured_event("tool_done", vec![("exit_code", "127")]);
        assert_eq!(line, "EVENT event=tool_done exit_code=127");
    }

    #[test]
    fn diagnostic_field_names_are_not_redacted() {
        // The model-picker / login diagnostics intentionally avoid field names
        // that collide with the secret-redaction heuristic (which masks any
        // field whose name contains key/token/secret/credential/...). If any of
        // these regress, the uploaded logs we ask users for would show
        // `<redacted>` instead of the boolean/count/env-var-name we need.
        for name in [
            "env_var",
            "input_len",
            "optional",
            "anthropic_api",
            "openai_api",
            "azure_api",
            "copilot_cred",
            "session_provider",
            "routes_in",
            "by_provider",
            "requested_model",
            "route_provider",
        ] {
            assert_eq!(
                redact_auth_field(name, "value"),
                "value",
                "diagnostic field `{name}` should not be redacted",
            );
        }
    }

    #[test]
    fn bounds_complete_records_at_utf8_boundaries() {
        let dir = std::env::temp_dir().join(format!(
            "jcode-log-utf8-{}-{}",
            std::process::id(),
            Local::now().timestamp_nanos_opt().unwrap(),
        ));
        std::fs::create_dir(&dir).unwrap();
        use chrono::TimeZone;
        let now = Local.with_ymd_and_hms(2026, 12, 31, 23, 59, 59).unwrap();
        let mut logger = Logger::open(dir.clone(), now).unwrap();
        let prefix = "[2026-12-31 23:59:59.000] [INFO] ";
        let fit = MAX_RECORD_BYTES - prefix.len() - 1;
        let exact = "a".repeat(fit);
        logger.write_at(now, "INFO", &exact);
        let kept = "b".repeat(fit - TRUNCATED.len() - 1);
        let huge = format!("{kept}🦀{}", "c".repeat(4 * MAX_RECORD_BYTES));
        logger.write_at(now, "INFO", &huge);
        logger.write_at(now, "INFO", "after");
        assert_eq!(
            std::fs::read_to_string(log_file::daily_path(&dir, now.date_naive())).unwrap(),
            format!("{prefix}{exact}\n{prefix}{kept}{TRUNCATED}\n{prefix}after\n")
        );
        let context = LogContext {
            session: Some(format!("{}🦀", "s".repeat(19))),
            provider: Some(huge),
            ..LogContext::default()
        };
        let prefix = context_prefix_for(&context);
        assert!(prefix.starts_with(&format!("[ses:{}|prv:", "s".repeat(19))));
        assert!(prefix.len() < MAX_RECORD_BYTES);
        drop(logger);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cleanup_removes_only_old_jcode_logs() {
        use std::fs::{self, File, OpenOptions};
        use std::io::Write;
        use std::time::{Duration, SystemTime};

        let dir = std::env::temp_dir().join(format!(
            "jcode-log-cleanup-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).expect("create temp log dir");

        let old_mtime = SystemTime::now() - Duration::from_secs(60 * 60 * 24 * 30);

        let write = |name: &str, age_old: bool| {
            let path = dir.join(name);
            let mut f = File::create(&path).expect("create file");
            f.write_all(b"x").ok();
            if age_old {
                f.set_modified(old_mtime).expect("set mtime");
            }
            path
        };

        let old_log = write("jcode-2000-01-01.log", true);
        let old_backup = write("jcode-2000-01-01.1.log", true);
        let old_compacted = write("jcode-2000-01-01.zst.log", true);
        let old_desktop = write("jcode-desktop-2000-01-01.log", true);
        let new_log = write("jcode-2099-01-01.log", false);
        let new_backup = write("jcode-2099-01-02.1.log", false);
        let old_memory = write("memory-events-2000-01-01.jsonl", true);
        let old_other = write("notes-2000-01-01.txt", true);
        let oldest_recent = write("jcode-2099-01-01.log.001", false);
        let middle_recent = write("jcode-2099-01-01.log.002", false);
        let oversized_recent = write("jcode-2099-01-01.log.003", false);
        for (path, mb) in [
            (&oldest_recent, 120),
            (&middle_recent, 120),
            (&oversized_recent, 300),
            (&new_log, 40),
        ] {
            OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_len(mb * 1024 * 1024)
                .unwrap();
        }
        let subdir = dir.join("memory");
        fs::create_dir_all(&subdir).expect("create subdir");

        log_file::cleanup(&dir, chrono::NaiveDate::from_ymd_opt(2099, 1, 1).unwrap());

        assert!(!old_log.exists(), "old jcode log should be deleted");
        assert!(!old_backup.exists(), "old backup should be deleted");
        assert!(
            !old_compacted.exists(),
            "old compacted log should be deleted"
        );
        assert!(!old_desktop.exists(), "old desktop log should be deleted");
        assert!(new_log.exists(), "recent jcode log must survive");
        assert!(middle_recent.exists(), "newest archive must survive");
        assert!(
            !oversized_recent.exists(),
            "an archive that cannot fit must not evict all others"
        );
        assert!(
            !oldest_recent.exists(),
            "oldest archive must yield to the size budget"
        );
        assert!(new_backup.exists(), "recent backup must survive");
        assert!(old_memory.exists(), "memory-events jsonl must survive");
        assert!(old_other.exists(), "unrelated files must survive");
        assert!(subdir.is_dir(), "subdirectories must survive");

        fs::remove_dir_all(&dir).ok();
    }
}
