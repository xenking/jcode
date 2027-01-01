use crate::message::{ContentBlock, Role};
use crate::session::{RenderedMessage, Session};
use jcode_base::request_usage::ApiEquivalents;
use jcode_harness_api::history_trace::{
    HistoryAttempt, HistoryTrace, HistoryUsage, MAX_HISTORY_ATTEMPTS,
};
use std::cell::LazyCell;
use std::collections::HashMap;

pub(super) fn project(session: &Session, rows: &[RenderedMessage]) -> Vec<Option<HistoryTrace>> {
    let mut traces = vec![None; rows.len()];
    let prices = LazyCell::new(|| ApiEquivalents::for_session(session.id()));
    let mut ordinal = 0;
    let mut start = None;
    for (i, row) in rows.iter().enumerate() {
        if row.role != "user" {
            continue;
        }
        if let Some(owner) = start.take() {
            attach(
                session,
                &rows[owner..i],
                &mut traces[owner..i],
                ordinal,
                &prices,
            );
        }
        // An explicit OpenRig delivery starts an execution turn, never a
        // human prompt, authorization or a cue to retire the user's queue.
        let openrig = matches!(
            &row.author,
            Some(jcode_session_types::MessageAuthor::Automation { source }) if source == "openrig"
        );
        if super::is_owner_prompt(row) || openrig {
            ordinal += 1;
            start = Some(i);
        }
    }
    if let Some(owner) = start {
        attach(
            session,
            &rows[owner..],
            &mut traces[owner..],
            ordinal,
            &prices,
        );
    }
    traces
}

fn attach(
    session: &Session,
    rows: &[RenderedMessage],
    traces: &mut [Option<HistoryTrace>],
    ordinal: usize,
    prices: &LazyCell<ApiEquivalents, impl FnOnce() -> ApiEquivalents>,
) {
    let (Some(owner), Some(start)) = (&rows[0].id, rows[0].stored_index) else {
        return;
    };
    let stored = session.iter_messages().as_slice();
    let info = HistoryTrace {
        version: 1,
        turn_row_id: owner.clone(),
        turn_ordinal: ordinal,
        tool_started_at_ms: None,
        attempts: Vec::new(),
        omitted_attempts: 0,
    };
    if !info.valid_for(owner, "user") || start >= stored.len() {
        return;
    }
    let mut visible = HashMap::new();
    let mut tool_results = HashMap::new();
    let mut last = start;
    for (i, row) in rows.iter().enumerate() {
        let (Some(id), Some(position)) = (&row.id, row.stored_index) else {
            continue;
        };
        if position < start || position >= stored.len() || !info.valid_for(id, &row.role) {
            continue;
        }
        let mut trace = info.clone();
        last = last.max(position);
        if row.role == "assistant" {
            visible.entry(position).or_insert(i);
        } else if row.role == "tool"
            && let Some(call) = &row.tool_data
            && !call.id.is_empty()
        {
            let source = &stored[position];
            let mut results = source.content.iter().filter_map(|block| match block {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id),
                _ => None,
            });
            if source.role == Role::User
                && results.next() == Some(&call.id)
                && results.next().is_none()
                && source.tool_duration_ms == row.tool_duration_ms
            {
                trace.tool_started_at_ms = source.tool_started_at_ms;
                if trace.tool_interval(row.tool_duration_ms).is_none() {
                    trace.tool_started_at_ms = None;
                }
            }
            tool_results
                .entry(call.id.as_str())
                .and_modify(|v| *v = None)
                .or_insert(Some(i));
        }
        traces[i] = Some(trace);
    }
    // A call ID repeated by two assistant messages cannot identify either
    // request, even if only one result was restored in this history.
    let mut calls = std::collections::HashSet::new();
    for message in &stored[start..=last] {
        if message.role == Role::Assistant {
            for item in message.content.iter() {
                if let ContentBlock::ToolUse { id, .. } = item
                    && !calls.insert(id.as_str())
                {
                    tool_results.remove(id.as_str());
                }
            }
        }
    }
    let mut round = 0;
    for (offset, message) in stored[start..=last].iter().enumerate() {
        if message.role != Role::Assistant {
            continue;
        }
        round += 1;
        let usage = message.token_usage.as_ref();
        let timings = match (usage, message.attempts_without_usage.as_deref()) {
            (Some(u), _) if !u.response_only => u.attempt_timings.as_slice(),
            (None, Some(timings)) => timings,
            _ => continue,
        };
        // Tool-only assistant rounds may have no rendered text. Only a visible
        // matching result can carry the timing for such a round.
        let index = visible.get(&(start + offset)).copied().or_else(|| {
            message.content.iter().find_map(|block| match block {
                ContentBlock::ToolUse { id, .. } => tool_results
                    .remove(id.as_str())
                    .flatten()
                    .filter(|&row| rows[row].stored_index.is_some_and(|at| at > start + offset)),
                _ => None,
            })
        });
        let Some(trace) = index.and_then(|i| traces[i].as_mut()) else {
            continue;
        };
        for (attempt, timing) in timings.iter().enumerate() {
            let started_at_ms = timing.sent_at.timestamp_millis();
            if trace.attempts.len() >= MAX_HISTORY_ATTEMPTS
                || !i64::try_from(timing.total_ms)
                    .is_ok_and(|duration| started_at_ms.checked_add(duration).is_some())
            {
                trace.omitted_attempts += 1;
                continue;
            }
            trace.attempts.push(HistoryAttempt {
                round,
                attempt: attempt + 1,
                started_at_ms,
                duration_ms: timing.total_ms,
                cancelled: timing.cancel_completed_ms.is_some(),
                usage: if attempt + 1 == timings.len() {
                    receipt(usage, timing, prices)
                } else {
                    None
                },
            });
        }
    }
}

fn receipt(
    usage: Option<&jcode_session_types::StoredTokenUsage>,
    timing: &jcode_session_types::AttemptTiming,
    prices: &LazyCell<ApiEquivalents, impl FnOnce() -> ApiEquivalents>,
) -> Option<HistoryUsage> {
    let identity = timing.identity.as_deref();
    let mut row = HistoryUsage {
        request_id: identity.and_then(|id| id.request_id.clone()),
        provider: identity.map(|id| id.provider.clone()),
        model: identity.map(|id| id.model.clone()),
        ..HistoryUsage::default()
    };
    if let Some(usage) = usage {
        row.prompt_tokens = usage.prompt_tokens.filter(|_| !usage.partial);
        row.output_tokens = (!usage.partial).then_some(usage.output_tokens);
        row.cache_read_tokens = usage.cache_read_input_tokens;
        row.metered_cost_nanos = usage.response_cost_nanos().map(|n| n.to_string());
        row.api_equivalent_nanos = identity
            .filter(|id| id.request_id.is_some() && usage.metered_cost_nanos.is_none())
            .and_then(|id| prices.nanos(id, usage))
            .map(|n| n.to_string());
    }
    (row.valid() && row != HistoryUsage::default()).then_some(row)
}

#[cfg(test)]
mod tests {
    use super::super::{HistoryPresentation, records};
    use super::*;
    use serde_json::{Value, json};

    fn usage(ms: u64) -> jcode_session_types::StoredTokenUsage {
        serde_json::from_value(json!({
            "input_tokens":20,"output_tokens":30,"prompt_tokens":24,
            "metered_cost_nanos":3500000,"cache_read_input_tokens":4,
            "attempt_timings":[{
                "sent_at":"2026-12-01T00:00:00Z","total_ms":ms,
                "identity":{"request_id":format!("request-{ms}"),"model":format!("model-{ms}"),"provider":"example"},
                "first_text_ms":12,"first_reasoning_ms":5,"active_stream_ms":50
            }]
        }))
        .unwrap()
    }

    #[test]
    fn history_trace_unknown_and_conflicting_counters_are_not_zero_or_billable() {
        let mut data = usage(55);
        data.partial = true;
        let mut timing = data.attempt_timings[0].clone();
        timing.identity = None;
        let prices = LazyCell::new(ApiEquivalents::default);
        assert!(receipt(None, &timing, &prices).is_none());
        let result = receipt(Some(&data), &timing, &prices).unwrap();
        assert_eq!(result.cache_read_tokens, Some(4));
        assert!(result.model.is_none());
        assert!(result.prompt_tokens.is_none() && result.output_tokens.is_none());
        assert!(result.metered_cost_nanos.is_none());
        data.partial = false;
        data.unpriced = true;
        assert!(
            receipt(Some(&data), &timing, &prices)
                .unwrap()
                .metered_cost_nanos
                .is_none()
        );
    }

    #[test]
    fn history_trace_prices_follow_the_recorded_session_model_and_counters() {
        use jcode_base::request_usage::{RequestRecord, record};
        let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let mut data = usage(55);
        let mut timing = data.attempt_timings[0].clone();
        let mut request = RequestRecord {
            request_id: "request-55".into(),
            session_id: "history-price".into(),
            provider: "example".into(),
            model: "model-55".into(),
            api_method: "subscription".into(),
            cached_input: 4,
            uncached_input: 20,
            cache_write: Some(0),
            output: 30,
            cost_micros: Some(451),
            estimated_cost: true,
            miss_reason: None,
            missed_tokens: 0,
        };
        record(&request).unwrap();
        let estimate = |data: &jcode_session_types::StoredTokenUsage,
                        timing: &jcode_session_types::AttemptTiming,
                        session: &str| {
            let prices = LazyCell::new(|| ApiEquivalents::for_session(session));
            receipt(Some(data), timing, &prices)
                .unwrap()
                .api_equivalent_nanos
        };
        let host = "history-price";
        assert_eq!(estimate(&data, &timing, host), None);
        data.metered_cost_nanos = None;
        assert_eq!(estimate(&data, &timing, host).as_deref(), Some("451000"));
        let prices = LazyCell::new(|| ApiEquivalents::for_session(host));
        let unmetered = receipt(None, &timing, &prices).unwrap();
        assert_eq!(unmetered.model.as_deref(), Some("model-55"));
        assert!(unmetered.api_equivalent_nanos.is_none());
        assert_eq!(estimate(&data, &timing, "other"), None);
        data.unpriced = true;
        assert_eq!(estimate(&data, &timing, host), None);
        data.unpriced = false;
        data.partial = true;
        assert_eq!(estimate(&data, &timing, host), None);
        data.partial = false;
        data.output_tokens += 1;
        assert_eq!(estimate(&data, &timing, host), None);
        data.output_tokens -= 1;
        timing.identity.as_mut().unwrap().model = "other".into();
        assert_eq!(estimate(&data, &timing, host), None);
        request.request_id = "other".into();
        request.estimated_cost = false;
        record(&request).unwrap();
        let id = timing.identity.as_mut().unwrap();
        id.model = request.model;
        id.request_id = Some(request.request_id);
        assert_eq!(estimate(&data, &timing, host), None);
    }

    fn text(s: &str) -> ContentBlock {
        ContentBlock::Text {
            text: s.into(),
            cache_control: None,
        }
    }

    #[test]
    fn history_trace_accepts_typed_openrig_delivery_without_changing_prompt_offsets() {
        let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let mut session = Session::create_with_id("history-openrig".into(), None, None);
        session.add_message(Role::User, vec![text("Automation openrig")]);
        session.set_last_message_author(Some(jcode_session_types::MessageAuthor::Automation {
            source: "unrelated".into(),
        }));
        session.add_message(Role::User, vec![text("work packet")]);
        session.set_last_message_author(Some(jcode_session_types::MessageAuthor::Automation {
            source: "openrig".into(),
        }));
        session.add_message_ext(Role::Assistant, vec![text("done")], None, Some(usage(200)));
        session.add_message(Role::User, vec![text("continue")]);
        let rows = records(&session, HistoryPresentation::Raw).unwrap();
        let rows: Vec<Value> = rows
            .iter()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(rows.len(), 4);
        assert!(rows[0].get("trace").is_none());
        assert_eq!(rows[1]["message"]["author"]["source"], "openrig");
        assert_eq!(rows[1]["trace"]["turn_ordinal"], 1);
        assert_eq!(rows[2]["trace"]["turn_row_id"], rows[1]["message"]["id"]);
        assert_eq!(rows[2]["trace"]["attempts"][0]["duration_ms"], 200);
        assert_eq!(rows[3]["trace"]["turn_ordinal"], 2);
        assert_eq!(rows[3]["prompt_offset"], 0);
    }

    #[test]
    fn history_trace_legacy_tools_and_malformed_boundaries_keep_duration_only() {
        let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let mut session = Session::create_with_id("history-legacy-tools".into(), None, None);
        session.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: "check".into(),
                cache_control: None,
            }],
        );
        for (id, start) in [
            ("old", None),
            ("negative", Some(-1)),
            ("overflow", Some(i64::MAX)),
        ] {
            session.add_message(
                Role::Assistant,
                vec![ContentBlock::ToolUse {
                    id: id.into(),
                    name: "read".into(),
                    input: json!({}),
                    thought_signature: None,
                }],
            );
            let result = vec![ContentBlock::ToolResult {
                tool_use_id: id.into(),
                content: "done".into(),
                is_error: None,
            }];
            if start.is_none() {
                session.add_tool_result(result, 35, None, None, None);
            } else {
                session.add_tool_result_with_start(result, 35, start, None, None, None);
            }
        }
        let stored = serde_json::to_vec(&session).unwrap();
        let restored: Session = serde_json::from_slice(&stored).unwrap();
        let rows = records(&restored, HistoryPresentation::Raw).unwrap();
        assert_eq!(rows.len(), 4);
        for raw in &rows[1..] {
            let record: Value = serde_json::from_str(raw).unwrap();
            assert_eq!(record["message"]["tool"]["duration_ms"], 35);
            assert!(record["trace"].get("tool_started_at_ms").is_none());
        }
    }

    fn tool_turn() -> Session {
        let mut session = Session::create_with_id("history-trace".into(), None, None);
        session.add_message(Role::User, vec![text("check")]);
        session.add_message_ext(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "t".into(),
                name: "read".into(),
                input: json!({"path":"only-in-input"}),
                thought_signature: None,
            }],
            None,
            Some(usage(250)),
        );
        session.add_tool_result_with_start(
            vec![ContentBlock::ToolResult {
                tool_use_id: "t".into(),
                content: "only-in-output".into(),
                is_error: Some(false),
            }],
            60,
            Some(1_000),
            None,
            None,
            None,
        );
        session.add_message_ext(
            Role::Assistant,
            vec![text("complete")],
            None,
            Some(usage(500)),
        );
        session
    }

    fn raw_rows(session: &Session) -> Vec<Value> {
        records(session, HistoryPresentation::Raw)
            .unwrap()
            .iter()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect()
    }

    #[test]
    fn history_trace_restores_tool_and_text_identities_without_usage() {
        let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let mut session = tool_turn();
        let mut messages = session.iter_messages().as_slice().to_vec();
        for (index, mut attempts) in [(1usize, usage(75).attempt_timings), (3, Vec::new())] {
            let message = &mut messages[index];
            attempts.extend(message.token_usage.take().unwrap().attempt_timings);
            message.attempts_without_usage = Some(attempts.into_boxed_slice());
        }
        session.replace_messages(messages);

        let restored: Session =
            serde_json::from_slice(&serde_json::to_vec(&session).unwrap()).unwrap();
        let totals = restored.token_usage_totals();
        assert!(totals.partial && totals.metered_cost_nanos.is_none());
        assert_eq!(totals.messages_with_token_usage, 0);
        let rows = raw_rows(&restored);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1]["message"]["tool"]["id"], "t");
        assert_eq!(
            rows[2]["message"]["response_stats"],
            json!({"tool_calls":1})
        );
        let retry = &rows[1]["trace"]["attempts"][0];
        assert_eq!(retry["duration_ms"], 75);
        assert!(retry.get("usage").is_none());
        for (round, count, duration) in [(1usize, 2, 250), (2, 1, 500)] {
            let attempts = rows[round]["trace"]["attempts"].as_array().unwrap();
            assert_eq!(attempts.len(), count);
            let last = attempts.last().unwrap();
            assert_eq!(last["round"], round);
            assert_eq!(last["attempt"], count);
            assert_eq!(last["duration_ms"], duration);
            assert_eq!(
                last["usage"],
                json!({
                    "request_id":format!("request-{duration}"), "provider":"example",
                    "model":format!("model-{duration}")
                })
            );
        }
    }

    #[test]
    fn history_trace_extra_timings_never_override_counters_mirrors_or_sender() {
        let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let mut session = tool_turn();
        let mut messages = session.iter_messages().as_slice().to_vec();
        for message in &mut messages {
            message.attempts_without_usage = Some(usage(77).attempt_timings.into_boxed_slice());
        }
        messages[3].token_usage.as_mut().unwrap().response_only = true;
        session.replace_messages(messages.clone());
        let rows = raw_rows(&session);
        assert!(rows[0]["trace"].get("attempts").is_none());
        let attempts = rows[1]["trace"]["attempts"].as_array().unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0]["duration_ms"], 250);
        assert_eq!(attempts[0]["usage"]["prompt_tokens"], 24);
        assert!(rows[2]["trace"].get("attempts").is_none());

        messages[0].author = Some(jcode_session_types::MessageAuthor::Automation {
            source: "unrelated".into(),
        });
        messages[1].token_usage = None;
        messages[3].token_usage = None;
        session.replace_messages(messages);
        assert!(
            raw_rows(&session)
                .iter()
                .all(|row| row.get("trace").is_none())
        );
    }

    #[test]
    fn history_trace_unmetered_retries_are_bounded_and_do_not_promote_a_retry() {
        let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let mut session = tool_turn();
        let mut messages = session.iter_messages().as_slice().to_vec();
        messages[3].token_usage = None;
        let timing = usage(500).attempt_timings.remove(0);
        messages[3].attempts_without_usage =
            Some(vec![timing; MAX_HISTORY_ATTEMPTS + 1].into_boxed_slice());
        session.replace_messages(messages);
        let rows = raw_rows(&session);
        let trace: HistoryTrace = serde_json::from_value(rows[2]["trace"].clone()).unwrap();
        assert_eq!(trace.omitted_attempts, 1);
        assert_eq!(trace.attempts.len(), MAX_HISTORY_ATTEMPTS);
        assert!(trace.attempts.iter().all(|a| a.usage.is_none()));
    }

    #[test]
    fn history_trace_uses_visible_rows_once_and_omits_derived_views() {
        let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let mut session = tool_turn();
        let raw = records(&session, HistoryPresentation::Raw).unwrap();
        let rows: Vec<Value> = raw
            .iter()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        let owner = &rows[0]["message"]["id"];
        assert!(owner.is_string());
        assert_eq!(rows[1]["trace"]["tool_started_at_ms"], 1_000);
        assert_eq!(rows[1]["message"]["tool"]["duration_ms"], 60);
        assert!(rows[0]["trace"].get("tool_started_at_ms").is_none());
        assert!(
            rows.last().unwrap()["trace"]
                .get("tool_started_at_ms")
                .is_none()
        );
        let mut durations = Vec::new();
        for row in &rows {
            let trace: HistoryTrace = serde_json::from_value(row["trace"].clone()).unwrap();
            assert_eq!(&row["trace"]["turn_row_id"], owner);
            assert_eq!(trace.turn_ordinal, 1);
            let payload = row["trace"].to_string();
            for field in [
                "first_reasoning_ms",
                "first_text_ms",
                "only-in",
                "active_stream_ms",
            ] {
                assert!(!payload.contains(field));
            }
            for a in &trace.attempts {
                let usage = a.usage.as_ref().unwrap();
                assert_eq!(usage.model, Some(format!("model-{}", a.duration_ms)));
                assert_eq!(usage.request_id, Some(format!("request-{}", a.duration_ms)));
                assert_eq!(usage.prompt_tokens, Some(24));
                assert_eq!(usage.cache_read_tokens, Some(4));
                assert_eq!(usage.metered_cost_nanos.as_deref(), Some("3500000"));
                durations.push(a.duration_ms);
            }
        }
        assert_eq!(durations, [250, 500]);
        let response = &rows.last().unwrap()["message"];
        assert_eq!(response["response_stats"]["prompt_scope"], "turn");
        assert_eq!(response["response_stats"]["prompt_tokens"], 48);
        assert_eq!(response["response_stats"]["metered_cost_nanos"], "7000000");
        let decoded: jcode_harness_api::HistoryMessage =
            serde_json::from_value(response.clone()).unwrap();
        assert_eq!(decoded.response_stats.unwrap().prompt_tokens, Some(48));
        for view in [HistoryPresentation::Clean, HistoryPresentation::Compact] {
            let rows = records(&session, view).unwrap();
            assert!(rows.iter().all(|s| {
                serde_json::from_str::<Value>(s)
                    .unwrap()
                    .get("trace")
                    .is_none()
            }));
        }
        session.add_message(Role::User, vec![text("check")]);
        let appended = records(&session, HistoryPresentation::Raw).unwrap();
        assert_eq!(&appended[..raw.len()], &raw);
        let last: Value = serde_json::from_str(appended.last().unwrap()).unwrap();
        assert_eq!(last["trace"]["turn_ordinal"], 2);
        assert_ne!(last["trace"]["turn_row_id"], *owner);
    }
}
