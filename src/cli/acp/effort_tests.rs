//! Regression tests for ACP reasoning-effort reporting (#2127).

use super::*;

fn effort_option(state: &SessionUiState) -> Value {
    session_config_options(state)
        .into_iter()
        .find(|option| option["id"] == CONFIG_ID_EFFORT)
        .expect("model with an effort ladder exposes reasoning_effort")
}

#[test]
fn unset_deepseek_effort_reports_provider_default_not_medium() {
    let state = SessionUiState {
        provider_name: Some("OpenCode Go".to_string()),
        model: Some("opencode-go:deepseek-v4.1-flash".to_string()),
        available_models: Vec::new(),
        reasoning_effort: None,
    };
    assert_eq!(effort_option(&state)["currentValue"], "high");
}

#[test]
fn explicit_effort_wins_over_provider_default() {
    let state = SessionUiState {
        provider_name: Some("deepseek".to_string()),
        model: Some("deepseek-v4-flash".to_string()),
        available_models: Vec::new(),
        reasoning_effort: Some("low".to_string()),
    };
    assert_eq!(effort_option(&state)["currentValue"], "low");
}

#[test]
fn unset_openai_effort_reports_medium_default() {
    let state = SessionUiState {
        provider_name: Some("openai".to_string()),
        model: Some("gpt-5.4".to_string()),
        available_models: Vec::new(),
        reasoning_effort: None,
    };
    assert_eq!(effort_option(&state)["currentValue"], "medium");
}

#[cfg(unix)]
#[tokio::test]
async fn model_changed_effort_replaces_previous_models_effort() {
    use tokio::io::AsyncWriteExt;

    let (client, server) = tokio::net::UnixStream::pair().unwrap();
    let (reader, writer) = client.into_split();
    let session = DaemonSession::new("s1".to_string(), reader, writer, 7).with_history(
        "s1".to_string(),
        PathBuf::new(),
        SessionUiState {
            provider_name: Some("openai".to_string()),
            model: Some("gpt-5.4".to_string()),
            available_models: Vec::new(),
            reasoning_effort: Some("low".to_string()),
        },
    );

    let (_server_reader, mut server_writer) = server.into_split();
    // A current daemon always serializes `reasoning_effort`; `null` means the
    // switch cleared the previous model's explicit effort.
    let event = json!({
        "type": "model_changed",
        "id": 7,
        "model": "opencode-go:deepseek-v4.1-flash",
        "provider_name": "OpenCode Go",
        "reasoning_effort": null,
    });
    server_writer
        .write_all(format!("{event}\n").as_bytes())
        .await
        .unwrap();

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.select_model("opencode-go:deepseek-v4.1-flash".to_string()),
    )
    .await
    .expect("model_changed should be consumed")
    .expect("model switch succeeds");

    let option = session
        .configuration_options()
        .await
        .into_iter()
        .find(|option| option["id"] == CONFIG_ID_EFFORT)
        .expect("model with an effort ladder exposes reasoning_effort");
    assert_eq!(
        option["currentValue"], "high",
        "cleared effort reports the new model's provider default"
    );
    assert!(session.effort_description().await.contains("`high`"));
}
