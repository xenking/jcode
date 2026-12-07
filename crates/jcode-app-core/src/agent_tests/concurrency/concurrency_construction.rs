use super::*;

struct IsolatedTelemetryEnv {
    _home: tempfile::TempDir,
    previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl IsolatedTelemetryEnv {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let previous = [
            "JCODE_HOME",
            "JCODE_NO_TELEMETRY",
            "JCODE_HOOK_SESSION_START",
            "JCODE_HOOK_SESSION_END",
        ]
        .into_iter()
        .map(|key| (key, jcode_env::var_os(key)))
        .collect();
        crate::env::set_var("JCODE_HOME", home.path());
        crate::env::set_var("JCODE_NO_TELEMETRY", "1");
        Self {
            _home: home,
            previous,
        }
    }
}

impl Drop for IsolatedTelemetryEnv {
    fn drop(&mut self) {
        for (key, value) in self.previous.drain(..) {
            match value {
                Some(value) => crate::env::set_var(key, value),
                None => crate::env::remove_var(key),
            }
        }
        crate::config::invalidate_config_cache();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn only_owned_sessions_emit_lifecycle_hooks() {
    let _lock = crate::storage::lock_test_env();
    let env = IsolatedTelemetryEnv::new();
    let _allow_hooks = jcode_base::hooks::TestHooksGuard::allow();
    let root = env._home.path();
    let script = root.join("count-hook.sh");
    std::fs::write(
        &script,
        "printf '%s %s\n' \"$JCODE_HOOK_SESSION_ID\" \"$JCODE_HOOK_EVENT\" >> \"${0%/*}/calls\"\n",
    )
    .unwrap();
    let command = format!("/bin/sh '{}'", script.display());
    crate::env::set_var("JCODE_HOOK_SESSION_START", &command);
    crate::env::set_var("JCODE_HOOK_SESSION_END", &command);
    crate::config::invalidate_config_cache();

    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::empty();
    let mut placeholder =
        Agent::new_provisional_with_initial_working_dir(provider.clone(), registry.clone(), None);
    placeholder.mark_closed_for_replacement();
    let mut real =
        Agent::new_provisional_with_initial_working_dir(provider.clone(), registry.clone(), None);
    real.activate_concurrency_tracking();
    real.activate_concurrency_tracking();
    real.mark_closed();
    let mut immediate = Agent::new(provider, registry);
    immediate.mark_closed();
    immediate.mark_closed();

    let mut expected = [real.session.id(), immediate.session.id()]
        .into_iter()
        .flat_map(|id| [format!("{id} session_start"), format!("{id} session_end")])
        .collect::<Vec<_>>();
    expected.sort();
    let ledger = root.join("calls");
    let read_calls = || {
        let mut seen = std::fs::read_to_string(&ledger)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        seen.sort();
        seen
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while read_calls().len() < expected.len() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(read_calls(), expected);
}

#[tokio::test]
async fn provisional_connection_does_not_track_until_logical_ownership_commits() {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedTelemetryEnv::new();
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new_provisional_with_initial_working_dir(provider, registry, None);
    assert!(
        !agent.has_concurrency_tracking(),
        "a viewer placeholder is not a live logical session"
    );
    agent.activate_concurrency_tracking();
    assert!(
        agent.has_concurrency_tracking(),
        "idle committed sessions must count before their first turn"
    );
    let first_guard = format!("{:?}", agent.concurrency_session);
    agent.activate_concurrency_tracking();
    assert_eq!(
        format!("{:?}", agent.concurrency_session),
        first_guard,
        "repeated subscribe must not create another incarnation"
    );
    agent.mark_closed();
    assert!(!agent.has_concurrency_tracking());
}

#[tokio::test]
async fn headless_parent_is_set_before_concurrency_tracking_begins() {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedTelemetryEnv::new();
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let child = Agent::new_with_parent_and_initial_working_dir(
        provider.clone(),
        registry,
        None,
        Some("coordinator-session".to_owned()),
    );
    assert_eq!(child.session.parent_id(), Some("coordinator-session"));
    let registry = Registry::new(provider.clone()).await;
    let root = Agent::new_with_parent_and_initial_working_dir(provider, registry, None, None);
    assert!(root.session.parent_id().is_none());
}

/// Reconnects after a reload build a provisional Agent that is immediately
/// replaced by the resumed session. Building its session-context message forks
/// git probes, so it is deferred until the Agent commits to a session.
#[tokio::test]
async fn provisional_agent_defers_session_context_until_committed() {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedTelemetryEnv::new();
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new_provisional_with_initial_working_dir(provider, registry, None);
    assert!(
        !agent.session.has_session_context_message(),
        "a placeholder must not build the session context"
    );
    agent.activate_concurrency_tracking();
    assert!(
        agent.session.has_session_context_message(),
        "a committed session gets its context message"
    );
}

/// Provisional placeholders are replaced by the resumed session on almost every
/// reload reconnect, so they must not write (and then delete) presence markers.
#[tokio::test]
async fn provisional_agent_defers_presence_markers_until_committed() {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedTelemetryEnv::new();
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new_provisional_with_initial_working_dir(provider, registry, None);
    let marker = crate::storage::active_pids_dir()
        .expect("active_pids dir")
        .join(agent.session.id());
    assert!(agent.session.status() == crate::session::SessionStatus::Active);
    assert!(
        !marker.exists(),
        "placeholder must not write a presence marker"
    );
    agent.activate_concurrency_tracking();
    assert_eq!(
        std::fs::read_to_string(&marker).ok().as_deref(),
        Some(std::process::id().to_string().as_str()),
        "a committed session registers its owning PID"
    );
    agent.mark_closed();
    assert!(!marker.exists());
}

/// A reload placeholder neither begins nor ends a process telemetry session.
/// Only a commit begins it, and replacement by a resumed session drops it.
#[tokio::test]
async fn provisional_agent_defers_telemetry_session_until_committed() {
    let _lock = crate::storage::lock_test_env();
    let _env = IsolatedTelemetryEnv::new();
    let provider: Arc<dyn Provider> = Arc::new(NativeAutoCompactionProvider);
    let registry = Registry::new(provider.clone()).await;
    let mut committed =
        Agent::new_provisional_with_initial_working_dir(provider.clone(), registry, None);
    assert!(committed.telemetry_session_deferred);
    committed.activate_concurrency_tracking();
    assert!(!committed.telemetry_session_deferred);

    let registry = Registry::new(provider.clone()).await;
    let mut replaced = Agent::new_provisional_with_initial_working_dir(provider, registry, None);
    replaced.mark_closed_for_replacement();
    assert!(!replaced.telemetry_session_deferred);
    assert!(!replaced.has_concurrency_tracking());
}
