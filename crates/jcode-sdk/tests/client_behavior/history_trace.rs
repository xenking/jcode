use super::*;
use jcode_harness_api::history_trace::HISTORY_TRACE_CAPABILITY;
use serde_json::json;

fn fixture(session: &'static str) -> JcodeClient {
    fake_harness(move |frame, writer| {
        assert!(matches!(
            frame.request,
            ApiRequest::GetHistoryPage {
                clean_chat: false,
                compact_error_runs: false,
                ..
            }
        ));
        let mut fragments = Vec::new();
        for (index, version) in [1, 99, 1].into_iter().enumerate().rev() {
            let mut row = json!({
                "message":{"role":"assistant","id":format!("row-{index}"),"content":"public text",
                    "response_stats":{"input_tokens":248,"output_tokens":32,"prompt_tokens":124,
                    "turn_prompt_tokens":248,"metered_cost_nanos":9007199254740993u64}},
                "images":[],
                "trace":{"version":version,"turn_row_id":"human","turn_ordinal":2,"attempts":[
                    {"round":1,"attempt":1,"started_at_ms":1000,"duration_ms":500,
                     "usage":{"model":"example","provider":"test","prompt_tokens":25,
                     "cache_read_tokens":8,"metered_cost_nanos":"9007199254740993"}}
                ]}
            });
            if index == 1 {
                row["message"]["response_stats"] = json!({"prompt_tokens":124});
            } else if index == 2 {
                row["message"]["response_stats"] =
                    json!({"prompt_tokens":248,"prompt_scope":"turn"});
                row["trace"]["attempts"] = json!("malformed");
            }
            let row = row.to_string();
            fragments.push(json!({"index":index,"start":0,"total":row.len(),"text":row}));
        }
        reply(
            frame,
            ApiEvent::HistoryPage {
                session_id: session.into(),
                fragments,
                before: None,
            },
            writer,
        );
    })
}

#[test]
fn history_trace_requires_this_session_and_capability_and_skips_unknown_versions() {
    let mut client = fixture("s");
    let fallback = client.get_history_page_with_trace("s", None).unwrap();
    assert_eq!(fallback.traces, vec![None, None, None]);
    client.capabilities.push(HISTORY_TRACE_CAPABILITY.into());
    let loaded = client.get_history_page_with_trace("s", None).unwrap();
    assert_eq!(loaded.page.messages.len(), 3);
    let stats = loaded.page.messages[0].response_stats.as_ref().unwrap();
    assert_eq!(stats.prompt_tokens, Some(248));
    assert_eq!(
        loaded.page.messages[1]
            .response_stats
            .as_ref()
            .unwrap()
            .prompt_tokens,
        None
    );
    assert_eq!(
        loaded.page.messages[2]
            .response_stats
            .as_ref()
            .unwrap()
            .prompt_tokens,
        Some(248)
    );
    assert_eq!(stats.metered_cost_nanos, Some(9007199254740993));
    assert_eq!(
        loaded.traces[0].as_ref().unwrap().attempts[0].duration_ms,
        500
    );
    let usage = loaded.traces[0].as_ref().unwrap().attempts[0]
        .usage
        .as_ref()
        .unwrap();
    assert_eq!(usage.model.as_deref(), Some("example"));
    assert_eq!(usage.cache_read_tokens, Some(8));
    assert_eq!(
        usage.metered_cost_nanos.as_deref(),
        Some("9007199254740993")
    );
    assert_eq!(loaded.traces.len(), 3);
    assert!(loaded.traces[1..].iter().all(Option::is_none));
    assert_eq!(
        loaded.page.messages,
        client.get_history_page("s", None).unwrap().messages
    );
    assert!(
        fixture("other")
            .get_history_page_with_trace("s", None)
            .is_err()
    );
}

#[test]
fn history_trace_preserves_a_single_attributable_api_estimate() {
    let mut client = fake_harness(move |frame, writer| {
        let mut fragments = vec![];
        for (index, extra) in [
            json!({}),
            json!({"metered_cost_nanos": "1"}),
            json!({"api_equivalent_nanos":"18446744073709551616"}),
            json!({"request_id":null}),
            json!({"model":null}),
            json!({"output_tokens":null}),
        ]
        .into_iter()
        .enumerate()
        .rev()
        {
            let mut usage = json!({"request_id":"r","model":"example","provider":"test",
                "prompt_tokens":25,"output_tokens":2,"api_equivalent_nanos":"9007199254741000"});
            usage
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let row = json!({
                "message":{"role":"assistant","id":format!("row-{index}"),"content":"text"},
                "images":[],
                "trace":{"version":1,"turn_row_id":"human","turn_ordinal":2,"attempts":[
                    {"round":1,"attempt":1,"started_at_ms":1000,"duration_ms":500,"usage":usage}
                ]}
            })
            .to_string();
            fragments.push(json!({"index":index,"start":0,"total":row.len(),"text":row}));
        }
        reply(
            frame,
            ApiEvent::HistoryPage {
                session_id: "s".into(),
                fragments,
                before: None,
            },
            writer,
        );
    });
    client.capabilities.push(HISTORY_TRACE_CAPABILITY.into());
    let loaded = client.get_history_page_with_trace("s", None).unwrap();
    let usage = loaded.traces[0].as_ref().unwrap().attempts[0]
        .usage
        .as_ref()
        .unwrap();
    assert_eq!(
        usage.api_equivalent_nanos.as_deref(),
        Some("9007199254741000")
    );
    assert!(usage.metered_cost_nanos.is_none());
    assert_eq!(loaded.page.messages.len(), 6);
    assert!(loaded.traces[1..].iter().all(Option::is_none));
}

#[test]
fn history_trace_rejects_non_progressing_page_and_empty_fragment() {
    for cursor in ["same", "other"] {
        let client = fake_harness(move |frame, writer| {
            reply(
                frame,
                ApiEvent::HistoryPage {
                    session_id: "s".into(),
                    fragments: vec![json!({"index":0,"start":1,"total":1,"text":""})],
                    before: Some(cursor.into()),
                },
                writer,
            );
        });
        let error = client
            .get_history_page_with_trace("s", Some("same".into()))
            .unwrap_err();
        assert!(error.to_string().contains(if cursor == "same" {
            "Repeated"
        } else {
            "fragment"
        }));
    }
}

#[test]
fn history_trace_tool_times_are_row_local_and_never_derived_from_message_times() {
    let mut client = fake_harness(|frame, writer| {
        let fragments = [
            ("tool", Some(1020), Some(0)),
            ("tool", None, Some(35)),
            ("tool", Some(800), Some(185)),
            ("assistant", Some(810), Some(50)),
            ("tool", Some(1200), None),
            ("tool", Some(i64::MAX), Some(1)),
        ]
        .into_iter().enumerate().rev()
        .map(|(index,(role, start, duration))| {
            let text = json!({
                "message":{"role":role,"id":format!("row-{index}"),"content":"done","timestamp_ms":5000,
                    "tool":{"id":format!("call-{index}"),"name":"read","duration_ms":duration}},
                "images":[],
                "trace":{"version":1,"turn_row_id":"human","turn_ordinal":2,"tool_started_at_ms":start}
            }).to_string();
            json!({"index":index,"start":0,"total":text.len(),"text":text})
        })
        .collect();
        reply(
            frame,
            ApiEvent::HistoryPage {
                session_id: "s".into(),
                fragments,
                before: None,
            },
            writer,
        );
    });
    client.capabilities.push(HISTORY_TRACE_CAPABILITY.into());
    let rows = client.get_history_page_with_trace("s", None).unwrap();
    assert_eq!(rows.page.messages.len(), 6);
    assert_eq!(
        rows.traces[0].as_ref().unwrap().tool_interval(Some(0)),
        Some((1020, 1020))
    );
    assert!(
        rows.traces[1]
            .as_ref()
            .unwrap()
            .tool_started_at_ms
            .is_none()
    );
    assert_eq!(
        rows.traces[2].as_ref().unwrap().tool_interval(Some(185)),
        Some((800, 985))
    );
    assert!(rows.traces[3..].iter().all(Option::is_none));
}

#[test]
fn history_snapshot_has_an_exact_reader_boundary_for_repeated_prompts() {
    let prompt = || ApiEvent::PeerUserMessage {
        session_id: "s".into(),
        content: "again".into(),
    };
    let client = fake_harness(move |frame, writer| {
        assert!(matches!(frame.request, ApiRequest::GetHistory { .. }));
        push(
            ApiEvent::PeerUserMessage {
                session_id: "other".into(),
                content: "unrelated".into(),
            },
            writer,
        );
        push(prompt(), writer);
        reply(
            frame,
            ApiEvent::History {
                session_id: "s".into(),
                messages: vec![jcode_sdk::HistoryMessage {
                    role: "user".into(),
                    content: "again".into(),
                    id: Some("row-1".into()),
                    timestamp_ms: None,
                    author: None,
                    attachments: vec![],
                    ask: None,
                    memory: None,
                    tool: None,
                    response_stats: None,
                }],
                images: vec![],
            },
            writer,
        );
        push(prompt(), writer);
    });
    let stream = client.events(Some("s"));
    let observer = client.events(Some("s"));
    for _ in 0..8 {
        let snapshot = stream.history_snapshot(&client, "s").unwrap();
        assert_eq!(snapshot.messages[0].content, "again");
        assert_eq!(snapshot.messages[0].id.as_deref(), Some("row-1"));
        assert_eq!(snapshot.preceding, vec![prompt()]);
        assert_eq!(stream.next_timeout(Duration::from_secs(2)), Some(prompt()));
        assert_eq!(
            observer.next_timeout(Duration::from_secs(2)),
            Some(prompt())
        );
        assert_eq!(
            observer.next_timeout(Duration::from_secs(2)),
            Some(prompt())
        );
    }
}

#[test]
fn history_page_snapshot_stops_at_first_fragment_even_when_prompts_repeat() {
    let prompt = || ApiEvent::PeerUserMessage {
        session_id: "s".into(),
        content: "again".into(),
    };
    let client = fake_harness(move |frame, writer| {
        let ApiRequest::GetHistoryPage { before, .. } = &frame.request else {
            panic!("expected a bounded request")
        };
        let record = r#"{"message":{"role":"user","content":"again"},"images":[]}"#;
        let (start, text, cursor) = if before.is_none() {
            (7, &record[7..], Some("head".into()))
        } else {
            assert_eq!(before.as_deref(), Some("head"));
            (0, &record[..7], None)
        };
        push(prompt(), writer);
        reply(
            frame,
            ApiEvent::HistoryPage {
                session_id: "s".into(),
                fragments: vec![json!({"index":1, "start":start,"total":record.len(),"text":text})],
                before: cursor,
            },
            writer,
        );
    });
    let stream = client.events(Some("s"));
    let (page, preceding) = stream.history_page_snapshot(&client, "s").unwrap();
    assert_eq!(page.messages[0].content, "again");
    assert_eq!(preceding, vec![prompt()]);
    assert_eq!(stream.next_timeout(Duration::from_secs(2)), Some(prompt()));
    assert!(stream.next_timeout(Duration::ZERO).is_none());
}

#[test]
fn session_catalog_requests_archives_only_for_the_restore_picker() {
    let client = fake_harness(|frame, writer| {
        let ApiRequest::ListSessions {
            include_archived,
            limit,
        } = &frame.request
        else {
            panic!("expected a session listing")
        };
        assert_eq!(*include_archived, limit.is_none());
        reply(
            frame,
            ApiEvent::Sessions {
                sessions: vec![],
                workers: Default::default(),
            },
            writer,
        );
    });
    client.list_sessions_limited(10).unwrap();
    client.list_sessions_with_options(true, None).unwrap();
}

#[test]
fn failed_snapshot_does_not_consume_live_events_or_cross_connections() {
    let client = fake_harness(|frame, writer| {
        push(
            ApiEvent::PeerUserMessage {
                session_id: "s".into(),
                content: "keep".into(),
            },
            writer,
        );
        reply(
            frame,
            ApiEvent::Error {
                code: jcode_sdk::api::ErrorCode::Internal,
                message: "try again".into(),
            },
            writer,
        );
    });
    let other = fake_harness(|_, _| panic!("wrong connection"));
    let stream = client.events(None);
    assert!(
        matches!(stream.history_snapshot(&other, "s"), Err(e) if e.kind == jcode_sdk::ErrorKind::InvalidOption)
    );
    assert!(stream.history_snapshot(&client, "s").is_err());
    assert!(stream.history_page_snapshot(&other, "s").is_err());
    assert!(stream.history_page_snapshot(&client, "s").is_err());
    assert!(
        matches!(stream.next_timeout(Duration::ZERO), Some(ApiEvent::PeerUserMessage { content, .. }) if content == "keep")
    );
    assert!(
        matches!(stream.next_timeout(Duration::ZERO), Some(ApiEvent::PeerUserMessage { content, .. }) if content == "keep")
    );
}
