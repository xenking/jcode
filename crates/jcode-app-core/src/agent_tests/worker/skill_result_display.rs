use super::*;
use crate::session::{Session, render_messages, tool_result_dir};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};

#[tokio::test]
async fn skill_result_displays_the_original_snapshot_live_and_after_reload() {
    let sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let skill_dir = sandbox.root().join("skills/display-probe");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let source = skill_dir.join("SKILL.md");
    let body = format!(
        "# Original\n\n{}\nLast line 🦀",
        "**Middle** é\n".repeat(1500)
    );
    std::fs::write(
        &source,
        format!("---\nname: display-probe\ndescription: Test display\n---\n\n{body}"),
    )
    .unwrap();
    let original = format!(
        "## Skill: display-probe\n\n**Base directory**: {}\n\n# Skill: display-probe\n\nTest display\n\n{body}",
        skill_dir.display()
    );

    let (provider_tx, provider_rx) = tokio_mpsc::channel(8);
    let provider = Arc::new(ChannelProvider(
        Arc::new(Mutex::new(Some(provider_rx))),
        None,
        false,
    ));
    let registry = Registry::new(provider.clone()).await;
    let mut agent = Agent::new(provider, registry.clone());
    agent.set_working_dir_for_pending_context(Some(sandbox.root().display().to_string()));
    agent.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "Load display-probe".into(),
            cache_control: None,
        }],
    );
    for event in [
        StreamEvent::ToolUseStart {
            id: "load".into(),
            name: "skill_manage".into(),
        },
        delta("load", r#"{"action":"load","name":"display-probe"}"#),
        end("load"),
        finish(),
    ] {
        provider_tx.send(Ok(event)).await.unwrap();
    }
    drop(provider_tx);
    let (events, mut rx) = tokio_mpsc::unbounded_channel();
    agent.run_turn_streaming_mpsc(events).await.unwrap();
    let done = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|event| match event {
            ServerEvent::ToolDone {
                id, output, error, ..
            } if id == "load" => {
                assert_eq!(error, None);
                Some(output)
            }
            _ => None,
        })
        .expect("live ToolDone");

    let id = agent.session_id();
    let saved = Session::load(id).unwrap();
    let receipt = saved
        .messages_for_provider_uncached()
        .into_iter()
        .flat_map(|message| message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } if tool_use_id == "load" => Some(content),
            _ => None,
        })
        .expect("provider history receipt");
    let digest = format!("{:x}", Sha256::digest(original.as_bytes()));
    let handle = format!("result:{digest}");
    assert!(receipt.starts_with("Result stored ("), "{receipt}");
    assert!(receipt.contains(&handle), "{receipt}");
    assert!(receipt.len() < 1024);

    let mut bytes = Vec::new();
    loop {
        let output = registry
            .execute(
                "read_result",
                json!({"handle": handle, "select": {"kind": "bytes", "offset": bytes.len()}}),
                crate::tool::ToolContext {
                    session_id: id.to_owned(),
                    message_id: "read".into(),
                    tool_call_id: "read".into(),
                    working_dir: None,
                    stdin_request_tx: None,
                    graceful_shutdown_signal: None,
                    execution_mode: crate::tool::ToolExecutionMode::Direct,
                },
            )
            .await
            .unwrap()
            .structured
            .unwrap();
        bytes.extend(STANDARD.decode(output["data"].as_str().unwrap()).unwrap());
        if output["next_offset"].is_null() {
            break;
        }
    }
    assert!(
        bytes == original.as_bytes(),
        "fixture differs from stored Skill output"
    );
    std::fs::write(&source, "This replacement must not be read.").unwrap();

    let history = |session: &Session| {
        render_messages(session)
            .into_iter()
            .find(|row| row.role == "tool")
            .expect("displayed tool result")
            .content
    };
    let restored = history(&Session::load(id).unwrap());
    assert!(
        done == original && restored == original,
        "expected {} snapshot bytes, live ToolDone got {} and restored history got {}. Receipt header: {}",
        original.len(),
        done.len(),
        restored.len(),
        receipt.lines().next().unwrap()
    );

    let (child, _) = crate::server::fork_session(id, None).unwrap();
    std::fs::remove_file(tool_result_dir(id).unwrap().join(digest)).unwrap();
    assert!(
        history(&Session::load(&child).unwrap()) == original,
        "inherited history lost the original snapshot when the parent artifact was removed"
    );
    let missing = history(&Session::load(id).unwrap());
    assert!(
        missing.contains("unavailable") && !missing.contains("read_result"),
        "{missing}"
    );
}
