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
        for (index, version) in [1, 99].into_iter().enumerate().rev() {
            let row = json!({
                "message":{"role":"assistant","id":format!("row-{index}"),"content":"public text",
                    "response_stats":{"input_tokens":248,"output_tokens":32,"prompt_tokens":124,
                    "turn_prompt_tokens":248,"metered_cost_nanos":9007199254740993u64}},
                "images":[],
                "trace":{"version":version,"turn_row_id":"human","turn_ordinal":2,"attempts":[
                    {"round":1,"attempt":1,"started_at_ms":1000,"duration_ms":500,
                     "usage":{"model":"example","provider":"test","prompt_tokens":25,
                     "cache_read_tokens":8,"metered_cost_nanos":"9007199254740993"}}
                ]}
            })
            .to_string();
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
    assert_eq!(fallback.traces, vec![None, None]);
    client.capabilities.push(HISTORY_TRACE_CAPABILITY.into());
    let loaded = client.get_history_page_with_trace("s", None).unwrap();
    assert_eq!(loaded.page.messages.len(), 2);
    let stats = loaded.page.messages[0].response_stats.as_ref().unwrap();
    assert_eq!(stats.prompt_tokens, Some(248));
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
    assert!(loaded.traces[1].is_none());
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
