use std::{
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use jcode_federation_types::{
    OpId,
    governance::{ReplayItem, SeatSelector},
};

use super::transcript_emission_tests::{
    Scripted, Step, await_flag, collect_turn, harness, next_transcript, optional_transcript,
    submit_send, subscribe, text_turn,
};
use crate::message::{ContentBlock, Role, StreamEvent};

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn shown_user_response_answer_is_emitted_as_message() {
    let _lock = crate::storage::lock_test_env();
    let provider = Scripted::new(vec![text_turn("unused", 1, 1)]);
    let h = harness(provider).await;
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    {
        let mut agent = h.agent.lock().await;
        agent.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: "question".into(),
                cache_control: None,
            }],
        );
        agent.add_message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "call-1".into(),
                name: "user_response".into(),
                input: serde_json::json!({"content": "# Answer\n\n**Markdown**"}),
                thought_signature: None,
            }],
        );
        agent.add_message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "call-1".into(),
                content: "Shown to the user.".into(),
                is_error: Some(false),
            }],
        );
    }
    let prompt = next_transcript(&mut reader).await;
    let call = next_transcript(&mut reader).await;
    let message = next_transcript(&mut reader).await;
    let extra = optional_transcript(&mut reader, Duration::from_millis(300)).await;
    task.abort();
    assert!(
        matches!(&prompt, ReplayItem::TranscriptPrompt { text, .. } if text == "question"),
        "{prompt:?}"
    );
    assert!(
        matches!(
            &call,
            ReplayItem::TranscriptToolCall { name, output, .. }
                if name == "user_response" && output == "Shown to the user."
        ),
        "{call:?}"
    );
    assert!(
        matches!(&message, ReplayItem::TranscriptMessage { text, .. }
            if text == "# Answer\n\n**Markdown**"),
        "{message:?}"
    );
    assert!(extra.is_none(), "unexpected item {extra:?}");
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn shown_user_response_answer_survives_assistant_commentary() {
    let _lock = crate::storage::lock_test_env();
    let provider = Scripted::new(vec![text_turn("unused", 1, 1)]);
    let h = harness(provider).await;
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    {
        let mut agent = h.agent.lock().await;
        agent.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: "question".into(),
                cache_control: None,
            }],
        );
        agent.add_message(
            Role::Assistant,
            vec![
                ContentBlock::Text {
                    text: "Let me answer.".into(),
                    cache_control: None,
                },
                ContentBlock::ToolUse {
                    id: "call-1".into(),
                    name: "user_response".into(),
                    input: serde_json::json!({"content": "# Answer"}),
                    thought_signature: None,
                },
            ],
        );
        agent.add_message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "call-1".into(),
                content: "Shown to the user.".into(),
                is_error: None,
            }],
        );
    }
    let prompt = next_transcript(&mut reader).await;
    let commentary = next_transcript(&mut reader).await;
    let call = next_transcript(&mut reader).await;
    let message = next_transcript(&mut reader).await;
    let extra = optional_transcript(&mut reader, Duration::from_millis(300)).await;
    task.abort();
    assert!(
        matches!(&prompt, ReplayItem::TranscriptPrompt { text, .. } if text == "question"),
        "{prompt:?}"
    );
    assert!(
        matches!(&commentary, ReplayItem::TranscriptMessage { text, .. }
            if text == "Let me answer."),
        "{commentary:?}"
    );
    assert!(
        matches!(&call, ReplayItem::TranscriptToolCall { name, .. }
            if name == "user_response"),
        "{call:?}"
    );
    assert!(
        matches!(&message, ReplayItem::TranscriptMessage { text, .. } if text == "# Answer"),
        "{message:?}"
    );
    assert!(extra.is_none(), "unexpected item {extra:?}");
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn idle_client_ask_record_does_not_open_turn_for_departed_seat() {
    let _lock = crate::storage::lock_test_env();
    let provider = Scripted::new(vec![text_turn("private reply", 1, 1)]);
    let h = harness(provider).await;
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    let record = jcode_session_types::AskRecord::opened_by_client(
        vec![jcode_session_types::AskQuestion {
            question: "Merge batch 1?".into(),
            header: None,
            options: ["Go", "No-go"]
                .map(|label| jcode_session_types::AskOption {
                    label: label.into(),
                    description: None,
                })
                .into(),
            multi_select: false,
            allow_other: false,
            approval: None,
        }],
        serde_json::from_str(r#"{"answers":[{"selected":["Go"]}]}"#).unwrap(),
        jcode_session_types::AskOpener {
            client: "Review hub".into(),
            key: "merge:1".into(),
        },
        "Jcode Desktop on the host machine".into(),
    );
    {
        let mut agent = h.agent.lock().await;
        agent.append_client_ask_record(record).unwrap();
    }
    let context = optional_transcript(&mut reader, Duration::from_millis(400)).await;
    assert!(
        matches!(
            &context,
            Some(ReplayItem::TranscriptPrompt {
                display_role: Some(role),
                ..
            }) if role == "system"
        ),
        "{context:?}"
    );
    h.gov.swarm.members.write().await.remove(&h.session);
    h.gov.swarm.swarms_by_id.write().await.remove("native");
    crate::server::harness_listener::federation::governance::member_left("native", &h.session);
    {
        let mut agent = h.agent.lock().await;
        agent.run_once("private after leave").await.unwrap();
    }
    let quiet = optional_transcript(&mut reader, Duration::from_millis(400)).await;
    task.abort();
    assert!(quiet.is_none(), "left seat emitted {quiet:?}");
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn force_stop_during_fallback_keeps_fallback_model_on_usage() {
    let _lock = crate::storage::lock_test_env();
    let started = Arc::new(AtomicBool::new(false));
    let provider = Scripted::new(vec![
        Step::Error("HTTP 429: usage_limit_reached".into()),
        Step::Events(vec![
            StreamEvent::TextDelta("from fallback".into()),
            StreamEvent::TokenUsage {
                input_tokens: Some(5),
                output_tokens: Some(2),
                cache_read_input_tokens: None,
                cache_creation_input_tokens: None,
            },
            StreamEvent::ToolUseStart {
                id: "call-1".into(),
                name: "missing_probe".into(),
            },
            StreamEvent::ToolInputDelta("{}".into()),
            StreamEvent::ToolUseEnd,
            StreamEvent::MessageEnd {
                stop_reason: Some("tool_use".into()),
            },
        ]),
        Step::Block {
            started: started.clone(),
            release: None,
            events: Vec::new(),
        },
    ]);
    let h = harness(provider).await;
    std::fs::write(
        h.home.path().join("config.toml"),
        "[agents]\nswarm_model_fallbacks = [\"claude:claude-sonnet-5-5\"]\n",
    )
    .unwrap();
    crate::config::Config::invalidate_cache();
    h.agent.lock().await.mark_swarm_worker().unwrap();
    let selector = SeatSelector {
        swarm: h.swarm,
        seat: h.seat,
    };
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    submit_send(
        &h.gov,
        selector,
        OpId::from_bytes([48; 16]),
        "fallback then block",
    )
    .await;
    await_flag(&started).await;
    assert!(crate::turn_cancel_registry::force_stop(&h.session));
    let items = collect_turn(&mut reader).await;
    task.abort();
    let usage_model = items.iter().find_map(|item| match item {
        ReplayItem::TranscriptUsage { model, .. } => model.clone(),
        _ => None,
    });
    assert!(
        usage_model
            .as_deref()
            .is_some_and(|model| model.contains("claude-sonnet-5-5")),
        "{usage_model:?}"
    );
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn idle_worker_report_does_not_open_turn_for_departed_seat() {
    let _lock = crate::storage::lock_test_env();
    let provider = Scripted::new(vec![text_turn("private reply", 1, 1)]);
    let h = harness(provider).await;
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    {
        let mut agent = h.agent.lock().await;
        agent
            .record_worker_report("worker report context", "delivery-1")
            .unwrap();
    }
    let context = optional_transcript(&mut reader, Duration::from_millis(400)).await;
    assert!(
        matches!(&context, Some(ReplayItem::TranscriptPrompt { text, .. })
            if text.contains("worker report context")),
        "{context:?}"
    );
    h.gov.swarm.members.write().await.remove(&h.session);
    h.gov.swarm.swarms_by_id.write().await.remove("native");
    crate::server::harness_listener::federation::governance::member_left("native", &h.session);
    {
        let mut agent = h.agent.lock().await;
        agent.run_once("private after leave").await.unwrap();
    }
    let quiet = optional_transcript(&mut reader, Duration::from_millis(400)).await;
    task.abort();
    assert!(quiet.is_none(), "left seat emitted {quiet:?}");
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn idle_client_context_message_does_not_open_turn_for_departed_seat() {
    let _lock = crate::storage::lock_test_env();
    let provider = Scripted::new(vec![text_turn("private reply", 1, 1)]);
    let h = harness(provider).await;
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    {
        let mut agent = h.agent.lock().await;
        agent
            .append_idle_context_message("client context", Vec::new(), None)
            .unwrap();
    }
    let context = optional_transcript(&mut reader, Duration::from_millis(400)).await;
    assert!(
        matches!(&context, Some(ReplayItem::TranscriptPrompt { text, .. })
            if text.contains("client context")),
        "{context:?}"
    );
    h.gov.swarm.members.write().await.remove(&h.session);
    h.gov.swarm.swarms_by_id.write().await.remove("native");
    crate::server::harness_listener::federation::governance::member_left("native", &h.session);
    {
        let mut agent = h.agent.lock().await;
        agent.run_once("private after leave").await.unwrap();
    }
    let quiet = optional_transcript(&mut reader, Duration::from_millis(400)).await;
    task.abort();
    assert!(quiet.is_none(), "left seat emitted {quiet:?}");
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn repaired_force_stopped_tool_result_is_emitted() {
    let _lock = crate::storage::lock_test_env();
    let provider = Scripted::new(vec![text_turn("unused", 1, 1)]);
    let h = harness(provider).await;
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    {
        let mut agent = h.agent.lock().await;
        agent.add_message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "call-1".into(),
                name: "missing_probe".into(),
                input: serde_json::json!({}),
                thought_signature: None,
            }],
        );
        let pending = agent.repair_force_stopped_tools(0);
        assert_eq!(pending.len(), 1);
    }
    let item = next_transcript(&mut reader).await;
    task.abort();
    assert!(
        matches!(
            &item,
            ReplayItem::TranscriptToolCall {
                call_id,
                name,
                output,
                is_error: true,
                ..
            } if call_id == "call-1"
                && name == "missing_probe"
                && output == "[Tool stopped by user]"
        ),
        "{item:?}"
    );
    drop(h.agent);
}
