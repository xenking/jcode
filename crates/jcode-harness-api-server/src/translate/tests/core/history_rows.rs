use super::*;

use jcode_base::compaction::CompactionEvent;
use jcode_base::message::{ContentBlock, Role};
use jcode_base::session::{Session, StoredCompactionState, StoredMessage};

fn text(value: &str) -> ContentBlock {
    ContentBlock::Text {
        text: value.into(),
        cache_control: None,
    }
}

fn tool_use(id: &str, name: &str) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input: json!({}),
        thought_signature: None,
    }
}

fn tool_result(tool_use_id: &str, content: &str) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id: tool_use_id.into(),
        content: content.into(),
        is_error: None,
    }
}

/// Render a stored session and translate it through the bridge exactly as a
/// Harness client receives a `history` reply.
fn harness_history(session: &Session) -> Vec<HistoryMessage> {
    let legacy: Vec<jcode_base::protocol::HistoryMessage> =
        jcode_base::session::render_messages(session)
            .into_iter()
            .map(jcode_base::protocol::HistoryMessage::from)
            .collect();
    let mut state = state_with_session();
    let out = state.api_request_to_legacy(&json!({"req": "get_history", "id": 91}));
    let Outbound::Legacy(request) = &out[0] else {
        panic!("expected history request")
    };
    let frames = state.legacy_event_to_api(&json!({
        "type": "history",
        "id": request["id"],
        "session_id": "s1",
        "messages": serde_json::to_value(&legacy).unwrap(),
        "activity": {"is_processing": false},
    }));
    let ApiEvent::History { messages, .. } = &frames[0].event else {
        panic!("expected history reply")
    };
    messages.clone()
}

fn row_signature(message: &HistoryMessage) -> String {
    format!(
        "{}\u{0}{}\u{0}{:?}\u{0}{:?}\u{0}{:?}",
        message.role,
        message.content,
        message.tool.as_ref().map(|tool| tool.id.as_str()),
        message.tool.as_ref().map(|tool| tool.name.as_str()),
        message.timestamp_ms
    )
}

fn rows_by_id(messages: &[HistoryMessage]) -> std::collections::BTreeMap<String, String> {
    let mut rows = std::collections::BTreeMap::new();
    for message in messages {
        let Some(id) = &message.id else {
            continue;
        };
        assert!(
            rows.insert(id.clone(), row_signature(message)).is_none(),
            "duplicate row id {id}"
        );
    }
    rows
}

fn stored_row_id(session: &Session, stored_index: usize, ordinal: usize) -> String {
    let message = session.message_at(stored_index).expect("stored message");
    let timestamp = message.timestamp.map(|at| at.timestamp_millis());
    let occurrence = session
        .cloned_messages()
        .iter()
        .take(stored_index)
        .filter(|prior| {
            prior.id == message.id && prior.timestamp.map(|at| at.timestamp_millis()) == timestamp
        })
        .count();
    let timestamp_key = timestamp.map_or_else(|| "none".to_string(), |ms| ms.to_string());
    format!(
        "{}:{}:{}:{}:{}",
        session.id(),
        message.id,
        timestamp_key,
        occurrence,
        ordinal
    )
}

#[test]
fn history_row_ids_are_unique_and_distinguish_equal_and_multi_row_messages() {
    let session_id = "session_row_ids";
    let mut session = Session::create_with_id(session_id.into(), None, None);
    let first_prompt = session.add_message(Role::User, vec![text("same prompt")]);
    let first_answer = session.add_message(Role::Assistant, vec![text("same answer")]);
    let second_prompt = session.add_message(Role::User, vec![text("same prompt")]);
    let second_answer = session.add_message(Role::Assistant, vec![text("same answer")]);
    let tool_call = session.add_message(
        Role::Assistant,
        vec![
            text("running tools"),
            tool_use("call_a", "bash"),
            tool_use("call_b", "bash"),
        ],
    );
    let tool_results = session.add_message(
        Role::User,
        vec![
            tool_result("call_a", "a output"),
            tool_result("call_b", "b output"),
        ],
    );

    let rows = harness_history(&session);
    let mut seen = std::collections::BTreeSet::new();
    for row in &rows {
        if matches!(row.role.as_str(), "user" | "assistant" | "tool") {
            let id = row
                .id
                .as_deref()
                .unwrap_or_else(|| panic!("stored row has no id: {row:?}"));
            assert!(seen.insert(id.to_owned()), "duplicate row id {id}");
            assert!(id.starts_with(&format!("{session_id}:")), "{id}");
        }
    }
    let rows_with = |role: &str, content: &str| -> Vec<&HistoryMessage> {
        rows.iter()
            .filter(|row| row.role == role && row.content == content)
            .collect()
    };
    let prompts = rows_with("user", "same prompt");
    assert_eq!(prompts.len(), 2);
    assert_eq!(first_prompt, session.message_at(0).unwrap().id);
    assert_eq!(first_answer, session.message_at(1).unwrap().id);
    assert_eq!(second_prompt, session.message_at(2).unwrap().id);
    assert_eq!(second_answer, session.message_at(3).unwrap().id);
    assert_eq!(tool_call, session.message_at(4).unwrap().id);
    assert_eq!(tool_results, session.message_at(5).unwrap().id);
    let expected_first = stored_row_id(&session, 0, 0);
    let expected_second = stored_row_id(&session, 2, 0);
    assert_eq!(prompts[0].id.as_deref(), Some(expected_first.as_str()));
    assert_eq!(prompts[1].id.as_deref(), Some(expected_second.as_str()));
    assert_ne!(prompts[0].id, prompts[1].id);
    let answers = rows_with("assistant", "same answer");
    assert_eq!(answers.len(), 2);
    assert_eq!(answers[0].id, Some(stored_row_id(&session, 1, 0)));
    assert_eq!(answers[1].id, Some(stored_row_id(&session, 3, 0)));
    assert_ne!(answers[0].id, answers[1].id);
    assert_eq!(
        rows_with("assistant", "running tools")[0].id,
        Some(stored_row_id(&session, 4, 0))
    );
    let tool_rows = rows_with("tool", "a output")
        .into_iter()
        .chain(rows_with("tool", "b output"))
        .collect::<Vec<_>>();
    assert_eq!(tool_rows.len(), 2);
    for (ordinal, row) in tool_rows.iter().enumerate() {
        assert_eq!(row.id, Some(stored_row_id(&session, 5, ordinal)));
    }
    assert_ne!(tool_rows[0].id, tool_rows[1].id);
}

#[test]
fn history_row_ids_survive_turns_restart_and_a_compaction_that_moves_rows() {
    let session_id = "session_stable_rows";
    let mut session = Session::create_with_id(session_id.into(), None, None);
    let first_prompt = session.add_message(Role::User, vec![text("turn one")]);
    assert_eq!(first_prompt, session.message_at(0).unwrap().id);
    session.add_message(Role::Assistant, vec![text("answer one")]);
    session.add_message(Role::User, vec![text("turn two")]);
    session.add_message(Role::Assistant, vec![text("answer two")]);
    let before_turn = harness_history(&session);
    let before_rows = rows_by_id(&before_turn);
    assert_eq!(before_rows.len(), 4);
    assert_eq!(
        before_turn[0].id.as_deref(),
        Some(stored_row_id(&session, 0, 0).as_str())
    );

    // Another turn appends rows without changing earlier ids.
    session.add_message(Role::User, vec![text("turn three")]);
    session.add_message(Role::Assistant, vec![text("answer three")]);
    let after_turn = harness_history(&session);
    let after_turn_rows = rows_by_id(&after_turn);
    assert_eq!(after_turn_rows.len(), 6);
    for (id, signature) in &before_rows {
        assert_eq!(
            after_turn_rows.get(id),
            Some(signature),
            "turn changed {id}"
        );
    }

    // Restart: the persisted record reloads and renders the same ids.
    let persisted = serde_json::to_vec(&session).unwrap();
    let resumed: Session = serde_json::from_slice(&persisted).unwrap();
    let after_restart = harness_history(&resumed);
    assert_eq!(rows_by_id(&after_restart), after_turn_rows);
    assert_eq!(after_restart.len(), after_turn.len());

    // Compaction prepends the notice and appends the divider, moving every
    // stored row; their ids and content stay the same.
    session.record_compaction_event(
        &CompactionEvent {
            trigger: "manual".into(),
            method: Some("summary".into()),
            pre_tokens: Some(1000),
            post_tokens: Some(400),
            tokens_saved: Some(600),
            duration_ms: Some(10),
            messages_dropped: None,
            messages_compacted: Some(4),
            summary_chars: Some(20),
            active_messages: Some(6),
        },
        Some("summary"),
        Some("summary text"),
    );
    session.adopt_compaction(Some(StoredCompactionState {
        summary_text: "summary text".into(),
        plan_context: None,
        openai_encrypted_content: None,
        snapcompact: None,
        covers_up_to_turn: 2,
        original_turn_count: 4,
        compacted_count: 2,
    }));
    let after_compaction = harness_history(&session);
    let notice = &after_compaction[0];
    assert_eq!(notice.role, "system");
    assert!(
        notice
            .content
            .starts_with("Earlier conversation compacted - ")
    );
    assert_eq!(notice.id, None);
    let divider = after_compaction.last().unwrap();
    assert_eq!(divider.role, "compaction");
    assert_eq!(divider.id, None);
    let after_compaction_rows = rows_by_id(&after_compaction);
    assert_eq!(after_compaction_rows, after_turn_rows);
    let moved = after_compaction
        .iter()
        .position(|row| row.id.as_deref() == Some(stored_row_id(&session, 0, 0).as_str()))
        .unwrap();
    assert_eq!(moved, 1);
    assert_eq!(
        after_turn
            .iter()
            .position(|row| row.id.as_deref() == Some(stored_row_id(&session, 0, 0).as_str()))
            .unwrap(),
        0
    );

    // A restart after compaction keeps the shifted rows and their ids.
    let persisted = serde_json::to_vec(&session).unwrap();
    let resumed_after_compaction: Session = serde_json::from_slice(&persisted).unwrap();
    let after_restart_compaction = harness_history(&resumed_after_compaction);
    assert_eq!(rows_by_id(&after_restart_compaction), after_compaction_rows);
    assert_eq!(after_restart_compaction[0].id, None);
    assert_eq!(after_restart_compaction.last().unwrap().id, None);
}

#[test]
fn history_display_rows_carry_no_id() {
    let session_id = "session_display_rows";
    let mut session = Session::create_with_id(session_id.into(), None, None);
    let prompt = session.add_message(Role::User, vec![text("hello")]);
    assert_eq!(prompt, session.message_at(0).unwrap().id);
    session.add_message(Role::Assistant, vec![text("answer")]);
    session.record_memory_injection(
        "recalled".into(),
        "recalled content".into(),
        1,
        0,
        Vec::new(),
        Vec::new(),
    );
    session.record_replay_display_message("error", None, "provider failed");
    session.record_compaction_event(
        &CompactionEvent {
            trigger: "manual".into(),
            method: Some("summary".into()),
            pre_tokens: Some(1000),
            post_tokens: Some(400),
            tokens_saved: Some(600),
            duration_ms: Some(10),
            messages_dropped: None,
            messages_compacted: Some(1),
            summary_chars: Some(12),
            active_messages: Some(1),
        },
        Some("summary"),
        Some("summary text"),
    );
    session.adopt_compaction(Some(StoredCompactionState {
        summary_text: "summary text".into(),
        plan_context: None,
        openai_encrypted_content: None,
        snapcompact: None,
        covers_up_to_turn: 1,
        original_turn_count: 1,
        compacted_count: 1,
    }));
    let rows = harness_history(&session);
    let notice = rows
        .iter()
        .find(|row| row.content.starts_with("Earlier conversation compacted - "))
        .expect("compaction notice");
    assert_eq!(notice.id, None);
    for role in ["memory", "error", "compaction"] {
        let row = rows
            .iter()
            .find(|row| row.role == role)
            .unwrap_or_else(|| panic!("missing display row {role}"));
        assert_eq!(row.id, None, "{role} row must not carry an id");
    }
    let prompt_row = rows
        .iter()
        .find(|row| row.role == "user")
        .expect("stored prompt");
    assert_eq!(prompt_row.id, Some(stored_row_id(&session, 0, 0)));
}

#[test]
fn retracted_message_row_and_id_are_gone_from_the_next_reply() {
    let session_id = "session_retracted_rows";
    let mut session = Session::create_with_id(session_id.into(), None, None);
    let kept = session.add_message(Role::User, vec![text("keep this")]);
    let retracted = session.add_message(Role::Assistant, vec![text("drop this")]);
    assert_eq!(kept, session.message_at(0).unwrap().id);
    assert_eq!(retracted, session.message_at(1).unwrap().id);
    let before = harness_history(&session);
    let retracted_id = stored_row_id(&session, 1, 0);
    assert!(
        before
            .iter()
            .any(|row| row.id.as_deref() == Some(retracted_id.as_str()))
    );

    session.truncate_messages(1);
    let after = harness_history(&session);
    assert!(
        !after
            .iter()
            .any(|row| row.id.as_deref() == Some(retracted_id.as_str()))
    );
    assert!(!after.iter().any(|row| row.content == "drop this"));
    let kept_id = stored_row_id(&session, 0, 0);
    let kept_row = after
        .iter()
        .find(|row| row.id.as_deref() == Some(kept_id.as_str()))
        .expect("kept row");
    assert_eq!(kept_row.content, "keep this");

    let replacement = session.add_message(Role::Assistant, vec![text("replacement")]);
    assert_eq!(replacement, session.message_at(1).unwrap().id);
    let next = harness_history(&session);
    assert!(
        !next
            .iter()
            .any(|row| row.id.as_deref() == Some(retracted_id.as_str()))
    );
    let replacement_row = next
        .iter()
        .find(|row| row.content == "replacement")
        .expect("replacement row");
    assert_eq!(replacement_row.id, Some(stored_row_id(&session, 1, 0)));
}

#[test]
fn peek_session_flattened_preview_rows_have_no_id() {
    let home = ScopedJcodeHome::new("peek-row-id");
    let dir = home.path.join("sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let record = json!({
        "messages": [{
            "role": "user",
            "content": "<system-reminder>not a prompt</system-reminder>"
        }, {
            "role": "user",
            "display_role": "jarvis_user",
            "content": "real voice prompt"
        }, {
            "id": "message_1",
            "role": "assistant",
            "content": [
                {"type": "text", "text": "first"},
                {"type": "text", "text": "second"}
            ]
        }]
    });
    std::fs::write(dir.join("case.json"), record.to_string()).unwrap();
    let mut state = BridgeState::default();
    let event = only_reply_event(state.api_request_to_legacy(
        &json!({"req": "peek_session", "session_id": "case", "limit": 12, "id": 1}),
    ));
    let ApiEvent::History { messages, .. } = event else {
        panic!("expected preview history")
    };
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, "jarvis_user");
    assert_eq!(messages[0].content, "real voice prompt");
    assert!(messages.iter().all(|message| message.id.is_none()));
    assert!(messages[1].content.contains("first"));
    assert!(messages[1].content.contains("second"));
}

#[test]
fn legacy_history_only_repairs_untyped_user_rows() {
    let content = "<system-reminder>legacy context</system-reminder>";
    for (role, expected) in [
        ("user", "system"),
        ("assistant", "assistant"),
        ("jarvis_user", "jarvis_user"),
    ] {
        let row =
            BridgeState::history_message(&json!({"role":role, "content":content, "id":"stable"}));
        assert_eq!(row.role, expected);
        assert_eq!(row.content, content);
        assert_eq!(row.id.as_deref(), Some("stable"));
    }
}

#[test]
fn history_row_ids_are_unique_and_stable_for_duplicate_and_empty_stored_ids() {
    let mut session = Session::create_with_id("session_duplicate_ids".into(), None, None);
    for index in 0..100 {
        let role = if index % 2 == 0 {
            Role::User
        } else {
            Role::Assistant
        };
        session.add_message(role, vec![text(&format!("message-{index}"))]);
    }
    let mut messages = session.cloned_messages();
    messages[10].id = "shared-id".into();
    messages[90].id = "shared-id".into();
    messages[20].id = String::new();
    messages[95].id = String::new();
    session.replace_messages(messages);

    let before = harness_history(&session);
    let ids: Vec<String> = before
        .iter()
        .map(|row| row.id.clone().expect("stored row id"))
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    let duplicates: Vec<&String> = ids
        .iter()
        .filter(|id| !seen.insert((*id).clone()))
        .collect();
    assert!(
        duplicates.is_empty(),
        "duplicate row ids in one history reply: {duplicates:?}"
    );
    let surviving_duplicate = before
        .iter()
        .find(|row| row.content == "message-90")
        .and_then(|row| row.id.clone())
        .expect("second duplicate row");
    let surviving_empty = before
        .iter()
        .find(|row| row.content == "message-95")
        .and_then(|row| row.id.clone())
        .expect("second empty-id row");

    session.adopt_compaction(Some(StoredCompactionState {
        summary_text: "summary".into(),
        plan_context: None,
        openai_encrypted_content: None,
        snapcompact: None,
        covers_up_to_turn: 47,
        original_turn_count: 50,
        compacted_count: 95,
    }));
    let after = harness_history(&session);
    let after_ids: Vec<String> = after.iter().filter_map(|row| row.id.clone()).collect();
    let mut after_seen = std::collections::BTreeSet::new();
    let after_duplicates: Vec<&String> = after_ids
        .iter()
        .filter(|id| !after_seen.insert((*id).clone()))
        .collect();
    assert!(
        after_duplicates.is_empty(),
        "duplicate row ids after compaction: {after_duplicates:?}"
    );
    assert!(!after.iter().any(|row| row.content == "message-10"));
    assert!(!after.iter().any(|row| row.content == "message-20"));
    assert_eq!(
        after
            .iter()
            .find(|row| row.content == "message-90")
            .and_then(|row| row.id.clone()),
        Some(surviving_duplicate)
    );
    assert_eq!(
        after
            .iter()
            .find(|row| row.content == "message-95")
            .and_then(|row| row.id.clone()),
        Some(surviving_empty)
    );
}

#[test]
fn history_row_ids_survive_middle_insertions_for_duplicate_ids() {
    let mut session = Session::create_with_id("session_insert_duplicate_ids".into(), None, None);
    session.add_message(Role::User, vec![text("first duplicate")]);
    session.add_message(Role::Assistant, vec![text("middle")]);
    session.add_message(Role::User, vec![text("second duplicate")]);
    let mut messages = session.cloned_messages();
    messages[0].id = "shared-id".into();
    messages[2].id = "shared-id".into();
    session.replace_messages(messages);
    let before = harness_history(&session);
    let row_id = |rows: &[HistoryMessage], content: &str| {
        rows.iter()
            .find(|row| row.content == content)
            .and_then(|row| row.id.clone())
            .expect("stored row id")
    };
    let first_id = row_id(&before, "first duplicate");
    let second_id = row_id(&before, "second duplicate");
    assert_ne!(first_id, second_id);

    // Recovery can insert missing tool results in the middle of the transcript
    // while the daemon restarts, shifting later stored indices.
    session.insert_message(
        1,
        StoredMessage {
            id: "message_inserted".into(),
            role: Role::User,
            content: vec![text("inserted recovery result")].into(),
            attachment_data: None,
            display_role: None,
            author: None,
            timestamp: None,
            tool_duration_ms: None,
            token_usage: None,
            codemode: None,
            ask: None,
            memory: None,
        },
    );
    let after = harness_history(&session);
    assert_eq!(row_id(&after, "first duplicate"), first_id);
    assert_eq!(row_id(&after, "second duplicate"), second_id);
    let ids: Vec<String> = after.iter().filter_map(|row| row.id.clone()).collect();
    let unique: std::collections::BTreeSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len(), "duplicate ids after insertion");
}

#[test]
fn history_tool_reports_a_failed_result() {
    let row = |failed: bool| {
        let row = json!({"role":"tool", "is_error": failed,
            "tool_data":{"id":"call", "name":"memory", "input":{}}});
        serde_json::to_value(BridgeState::history_tool(&row).unwrap()).unwrap()
    };
    assert_eq!(row(true)["is_error"], true);
    assert!(row(false).get("is_error").is_none());
}
