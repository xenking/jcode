/// A worker turn that does not come from spawn/assign (wake, reload resume,
/// direct message) must still move to the configured fallback model.
#[test]
fn worker_wake_turn_uses_configured_model_fallbacks() {
    let _guard = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    struct RestoreHome(Option<std::ffi::OsString>);
    impl Drop for RestoreHome {
        fn drop(&mut self) {
            match &self.0 {
                Some(home) => crate::env::set_var("JCODE_HOME", home),
                None => crate::env::remove_var("JCODE_HOME"),
            }
            crate::config::Config::invalidate_cache();
        }
    }
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());
    std::fs::write(
        home.path().join("config.toml"),
        "[agents]\nswarm_model_fallbacks = [\"claude:claude-sonnet-5-5\"]\n",
    )
    .unwrap();
    crate::config::Config::invalidate_cache();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            for (id, worker) in [("session_wake_worker", true), ("session_wake_user", false)] {
                let provider = RejectingPrimaryProvider {
                    model: Arc::new(StdMutex::new("deepseek-v4.1-flash".into())),
                    calls: Arc::new(StdMutex::new(Vec::new())),
                    quota_failure: true,
                };
                let provider_dyn: Arc<dyn Provider> = Arc::new(provider.clone());
                let registry = crate::tool::Registry::new(Arc::clone(&provider_dyn)).await;
                let session = crate::session::Session::create_with_id(id.into(), None, None);
                let mut agent = Agent::new_with_session(provider_dyn, registry, session, None);
                if worker {
                    agent.mark_swarm_worker().unwrap();
                }
                let lease = agent.claim_server_turn().unwrap();
                let (tx, _rx) = mpsc::unbounded_channel();
                let result = process_reserved_locked_message_with_server_failover(
                    &mut agent,
                    &lease,
                    "wake up",
                    Vec::new(),
                    None,
                    tx,
                )
                .await;
                assert_eq!(result.is_ok(), worker, "{id}: {result:?}");
                assert_eq!(
                    provider.calls.lock().unwrap().last().map(String::as_str)
                        == Some("claude-sonnet-5-5"),
                    worker,
                    "{id}: only a worker switches models on its own"
                );
            }
        });
}
