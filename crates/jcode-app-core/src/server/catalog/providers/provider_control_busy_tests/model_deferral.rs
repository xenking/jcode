//! Which switches wait for a turn, and that a switch the user made never reaches the chat.
use super::*;
use crate::message::{ContentBlock, Role};

async fn after_first_prompt(agent: &Arc<Mutex<Agent>>) {
    agent.lock().await.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "first prompt".into(),
            cache_control: None,
        }],
    );
}

async fn chat_setting_rows(agent: &Arc<Mutex<Agent>>) -> Vec<String> {
    agent
        .lock()
        .await
        .get_history()
        .into_iter()
        .filter(|row| row.role == "setting_change")
        .map(|row| row.content)
        .collect()
}

#[tokio::test]
async fn a_held_agent_lock_without_a_running_turn_applies_the_switch_now() {
    let _guard = crate::storage::lock_test_env();
    let _runtime = IsolatedRuntimeDir::new();
    let (provider, agent, tx, mut rx) = test_agent("session_attach_set_model").await;
    after_first_prompt(&agent).await;

    // Attach and history building hold the agent briefly; no turn runs.
    let holder = Arc::clone(&agent);
    let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _held = holder.lock().await;
        let _ = locked_tx.send(());
        tokio::time::sleep(Duration::from_millis(150)).await;
    });
    locked_rx.await.unwrap();

    handle_set_model(
        5,
        "test-model-b".to_string(),
        false,
        "session_attach_set_model",
        &agent,
        &tx,
    )
    .await;

    assert_eq!(provider.model(), "test-model-b");
    assert!(
        matches!(rx.try_recv(), Ok(ServerEvent::ModelChanged { id: 5, .. })),
        "no 'queued' answer when no turn runs"
    );
    assert!(chat_setting_rows(&agent).await.is_empty());
}

#[tokio::test]
async fn a_switch_deferred_behind_a_running_turn_applies_at_its_end_without_a_chat_row() {
    let _guard = crate::storage::lock_test_env();
    let _runtime = IsolatedRuntimeDir::new();
    let (provider, agent, tx, mut rx) = test_agent("session_turn_set_model").await;
    after_first_prompt(&agent).await;
    let turn = agent.lock().await;

    handle_set_model(
        6,
        "test-model-b".to_string(),
        true,
        turn.session_id(),
        &agent,
        &tx,
    )
    .await;
    assert!(matches!(
        rx.try_recv(),
        Ok(ServerEvent::ModelChangePending { id: 6, .. })
    ));
    assert_eq!(provider.model(), "test-model-a");

    drop(turn);
    let event = timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("the switch applies when the turn ends");
    assert!(matches!(
        event,
        Some(ServerEvent::ModelChanged { id: 6, .. })
    ));
    assert_eq!(provider.model(), "test-model-b");
    assert!(chat_setting_rows(&agent).await.is_empty());
}

#[tokio::test]
async fn a_worker_applies_a_manual_switch_before_its_next_request_in_the_same_turn() {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let _runtime = IsolatedRuntimeDir::new();
    let (provider, agent, tx, mut rx) = test_agent("session_worker_switch_boundary").await;
    after_first_prompt(&agent).await;
    let mut turn = agent.lock().await;
    turn.mark_swarm_worker().unwrap();
    let active = crate::turn_cancel_registry::register_active_turn(
        turn.session_id(),
        jcode_agent_runtime::InterruptSignal::new(),
    );

    handle_set_model(
        7,
        "test-model-b".to_string(),
        true,
        turn.session_id(),
        &agent,
        &tx,
    )
    .await;
    assert!(matches!(
        rx.try_recv(),
        Ok(ServerEvent::ModelChangePending { id: 7, .. })
    ));
    assert_eq!(provider.model(), "test-model-a");

    assert!(
        turn.prepare_worker_request_boundary(None, &active)
            .await
            .unwrap()
    );
    assert_eq!(provider.model(), "test-model-b");
    assert!(matches!(
        rx.try_recv(),
        Ok(ServerEvent::ModelChanged { id: 7, .. })
    ));
    let saved = crate::session::Session::load_startup_stub(turn.session_id()).unwrap();
    assert_eq!(saved.model(), Some("test-model-b"));
    let session_id = turn.session_id().to_owned();
    drop(active);
    drop(turn);
    drop(agent);

    let mut reopened = Agent::new_provisional_with_initial_working_dir(
        Arc::new(TestEffortProvider::default()),
        crate::tool::Registry::empty(),
        None,
    );
    assert_eq!(reopened.provider_model(), "test-model-a");
    reopened
        .restore_session_for_view(&session_id, false)
        .unwrap();
    assert_eq!(reopened.provider_model(), "test-model-b");
}

#[tokio::test]
async fn a_manual_selection_waits_for_an_explicit_turn_route_pin() {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let _runtime = IsolatedRuntimeDir::new();
    let (_, agent, tx, mut rx) = test_agent("session_switch_after_turn_pin").await;
    let mut turn = agent.lock().await;
    let pinned = Arc::new(TestEffortProvider::default());
    pinned.set_model("test-model-pinned").unwrap();
    turn.set_pinned_turn_route(
        pinned,
        &crate::provider::RouteSelection {
            model: "test-model-pinned".into(),
            runtime_key: jcode_provider_core::RuntimeKey::OpenAIOAuth,
            api_method: "openai-oauth".into(),
            provider_label: "OpenAI".into(),
            detail: String::new(),
        },
    )
    .unwrap();
    let active = crate::turn_cancel_registry::register_active_turn(
        turn.session_id(),
        jcode_agent_runtime::InterruptSignal::new(),
    );
    handle_set_model(
        11,
        "test-model-b".into(),
        true,
        turn.session_id(),
        &agent,
        &tx,
    )
    .await;
    assert!(matches!(
        rx.try_recv(),
        Ok(ServerEvent::ModelChangePending { .. })
    ));
    turn.prepare_worker_request_boundary(None, &active)
        .await
        .unwrap();
    assert_eq!(turn.provider_model(), "test-model-pinned");
    assert!(rx.try_recv().is_err());

    assert!(turn.finish_turn_failover());
    drop(active);
    drop(turn);
    assert!(matches!(
        timeout(Duration::from_secs(1), rx.recv()).await.unwrap(),
        Some(ServerEvent::ModelChanged {
            id: 11,
            error: None,
            ..
        })
    ));
    assert_eq!(agent.lock().await.provider_model(), "test-model-b");
}
