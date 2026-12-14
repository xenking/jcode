use super::*;
use crate::session::{StoredCompactionState, StoredDisplayRole};

fn text(value: impl Into<String>) -> ContentBlock {
    ContentBlock::Text {
        text: value.into(),
        cache_control: None,
    }
}

fn tool_use(id: &str, name: &str) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input: serde_json::json!({"questions": []}),
        thought_signature: None,
    }
}

fn tool_result(id: &str, content: impl Into<String>, is_error: Option<bool>) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id: id.into(),
        content: content.into(),
        is_error,
    }
}

fn image(data: &str) -> ContentBlock {
    ContentBlock::Image {
        media_type: "image/png".into(),
        data: data.into(),
    }
}

type Row = (usize, bool, String);

/// The reference: the full canonical render filtered by the classifier.
fn rendered_prompts(session: &Session) -> Vec<Row> {
    let (rows, _, _, _) = super::super::render_messages_and_images_with_ids(session, usize::MAX);
    rows.iter()
        .filter(|row| {
            !row.ask_receipt
                && is_owner_prompt_row(
                    &row.role,
                    row.tool_data.as_ref().map(|tool| tool.name.as_str()),
                    row.ask.is_some(),
                    &row.content,
                )
        })
        .enumerate()
        .map(|(ordinal, row)| (ordinal, row.role == "tool", row.content.clone()))
        .collect()
}

fn visited(session: &Session) -> (usize, Vec<Row>) {
    let mut seen = Vec::new();
    let total = session.visit_owner_prompts(|prompt| {
        seen.push((prompt.ordinal, prompt.ask, prompt.text.to_owned()))
    });
    (total, seen)
}

fn push_with_role(session: &mut Session, role: StoredDisplayRole, body: &str) {
    session.add_message(Role::User, vec![text(body)]);
    if let Some(message) = session.messages.last_mut() {
        message.display_role = Some(role);
    }
}

fn rich_session(big: usize) -> Session {
    let mut session = Session::create_with_id("owner-prompts-parity".into(), None, None);
    let blob = "A".repeat(big);
    session.add_message(Role::User, vec![text("first prompt")]);
    session.add_message(
        Role::Assistant,
        vec![
            ContentBlock::Reasoning {
                text: "thinking".into(),
            },
            text("answer"),
            tool_use("bash-1", "bash"),
            tool_use("ask-1", "ask"),
        ],
    );
    session.add_message(
        Role::User,
        vec![
            tool_result("bash-1", blob.clone(), None),
            image(&blob),
            text("[Attached image associated with the preceding tool result: shot.png]"),
        ],
    );
    session.add_message(
        Role::User,
        vec![tool_result(
            "ask-1",
            "User answers:\n{\"pick\":\"yes\"}",
            None,
        )],
    );
    session.add_message(
        Role::User,
        vec![text("look at this "), image(&blob), text("  and this  ")],
    );
    session.add_message(
        Role::User,
        vec![text("<system-reminder>hidden</system-reminder>")],
    );
    session.add_message(Role::User, vec![text("**Background task** `abc` finished")]);
    session.add_message(Role::User, vec![text("   ")]);
    session.add_message(
        Role::User,
        vec![text(jcode_todo_policy::TODO_OWNERSHIP_CONTINUATION_MESSAGE)],
    );
    push_with_role(&mut session, StoredDisplayRole::JarvisUser, "jarvis turn");
    push_with_role(&mut session, StoredDisplayRole::Swarm, "swarm note");
    session.add_message(Role::Assistant, vec![tool_use("ask-2", "ask")]);
    session.add_message(
        Role::User,
        vec![
            text("typed before reload"),
            tool_result(
                "ask-2",
                "[Tool 'ask' interrupted by server reload after 3s]",
                Some(true),
            ),
            text("typed after"),
        ],
    );
    session.add_message(Role::Assistant, vec![tool_use("ask-3", "ask")]);
    session.add_message(
        Role::User,
        vec![tool_result("ask-3", "not an answer", None)],
    );
    session.add_message(Role::User, vec![text(format!("huge {blob}"))]);
    session.add_message(Role::User, vec![text("last prompt")]);
    session
}

#[test]
fn visitor_matches_canonical_render_on_a_mixed_transcript() {
    let session = rich_session(64);
    let expected = rendered_prompts(&session);
    assert!(expected.len() >= 6, "{expected:?}");
    assert!(expected.iter().any(|(_, ask, _)| *ask));
    assert_eq!(visited(&session), (expected.len(), expected));
}

#[test]
fn window_matches_canonical_render_with_large_payloads() {
    let session = rich_session(4 << 20);
    let expected = rendered_prompts(&session);
    for (from, limit) in [(0, 1), (2, 3), (5, 100), (100, 5)] {
        let (total, rows) = session.owner_prompt_window(from, limit);
        assert_eq!(total, expected.len());
        let want: Vec<_> = expected.iter().skip(from).take(limit).cloned().collect();
        assert_eq!(rows, want, "from={from} limit={limit}");
    }
}

#[test]
fn compacted_prefix_prompts_keep_their_ordinals() {
    let mut session = rich_session(16);
    let compacted_count = session.messages.len() / 2;
    session.compaction = Some(
        StoredCompactionState {
            summary_text: "summary".into(),
            plan_context: None,
            openai_encrypted_content: None,
            snapcompact: None,
            covers_up_to_turn: 3,
            original_turn_count: 3,
            compacted_count,
        }
        .into(),
    );
    session.add_message(Role::User, vec![text("after compaction")]);
    let expected = rendered_prompts(&session);
    assert_eq!(visited(&session), (expected.len(), expected));
}

#[test]
fn settled_open_and_wait_are_one_owner_decision() {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let mut session = Session::create_with_id("owner-prompts-open-wait".into(), None, None);
    let answer = "User answers:\n{\"pick\":\"yes\"}";
    let mut record = AskRecord::from_legacy(answer).expect("legacy answer fixture");
    record.response.fields = Some(
        [(
            "approval_note".into(),
            serde_json::json!("retain this note"),
        )]
        .into(),
    );
    record.questions = vec![
        serde_json::from_value(serde_json::json!({
            "question": "Approve?", "options": [], "approval": {
                "server": "fixture", "tool": "read", "arguments": {}, "choices": ["allow_once"]
            }
        }))
        .unwrap(),
    ];
    let call = |id: &str, input: serde_json::Value| ContentBlock::ToolUse {
        id: id.into(),
        name: "ask".into(),
        input,
        thought_signature: None,
    };
    session.add_message(
        Role::Assistant,
        vec![call("open-call", serde_json::json!({"action":"open"}))],
    );
    session.add_message(
        Role::User,
        vec![tool_result(
            "open-call",
            r#"{"request_id":"ask-1","revision":0}"#,
            None,
        )],
    );
    crate::session::store_open_ask(&session.id, "open-call", &record).unwrap();
    session.add_message(
        Role::Assistant,
        vec![call(
            "wait-call",
            serde_json::json!({"action":"wait","request_id":"ask-1"}),
        )],
    );
    session.add_message(Role::User, vec![tool_result("wait-call", answer, None)]);
    session.messages.last_mut().unwrap().ask = Some(Box::new(record.clone()));
    assert_eq!(visited(&session).0, 1);
    let (rows, _, _, _) = super::super::render_messages_and_images_with_ids(&session, usize::MAX);
    let waiter = rows
        .iter()
        .find(|row| {
            row.tool_data
                .as_ref()
                .is_some_and(|tool| tool.id == "wait-call")
        })
        .unwrap();
    assert!(waiter.ask_receipt);
    assert_eq!(waiter.ask.as_deref(), Some(&record));
    assert_eq!(waiter.content, answer);
    assert_eq!(visited(&session).1, rendered_prompts(&session));

    // An unrelated wait with identical text remains an owner decision.
    session.add_message(
        Role::Assistant,
        vec![call(
            "orphan-wait",
            serde_json::json!({"action":"wait","request_id":"ask-other"}),
        )],
    );
    session.add_message(Role::User, vec![tool_result("orphan-wait", answer, None)]);
    session.messages.last_mut().unwrap().ask = Some(Box::new(record.clone()));
    assert_eq!(visited(&session).0, 2);
    assert_eq!(visited(&session).1, rendered_prompts(&session));

    // A second distinct open and answer is not merged by content.
    session.add_message(
        Role::Assistant,
        vec![call("open-2", serde_json::json!({"action":"open"}))],
    );
    session.add_message(
        Role::User,
        vec![tool_result(
            "open-2",
            r#"{"request_id":"ask-2","revision":0}"#,
            None,
        )],
    );
    crate::session::store_open_ask(&session.id, "open-2", &record).unwrap();
    session.add_message(
        Role::Assistant,
        vec![call(
            "wait-2",
            serde_json::json!({"action":"wait","request_id":"ask-2"}),
        )],
    );
    session.add_message(Role::User, vec![tool_result("wait-2", answer, None)]);
    session.messages.last_mut().unwrap().ask = Some(Box::new(record));
    assert_eq!(visited(&session).0, 3);
    assert_eq!(visited(&session).1, rendered_prompts(&session));
    session.save().unwrap();
    let restored = Session::load(&session.id).unwrap();
    assert_eq!(visited(&restored).0, 3);
    assert_eq!(visited(&restored).1, rendered_prompts(&restored));
    let (rows, _, _, _) = super::super::render_messages_and_images_with_ids(&restored, usize::MAX);
    let receipt = rows
        .iter()
        .find(|row| {
            row.tool_data
                .as_ref()
                .is_some_and(|tool| tool.id == "wait-call")
        })
        .unwrap();
    let record = receipt.ask.as_ref().unwrap();
    assert!(record.questions[0].approval.is_some());
    assert_eq!(record.response.approval_note(), Some("retain this note"));
}
