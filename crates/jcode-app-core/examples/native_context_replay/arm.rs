//! Counterfactual controls. A forced fold is a mechanical sensitivity
//! experiment. It is never attributed to the archived assistant.
use super::{
    CompactionManager, CompactionReplayFormat, ContentBlock, Message, Metrics, Role, Session,
    StoredMessage,
};
use jcode_app_core::tool::Registry;
use jcode_base::config::NativeContextMode;
use jcode_base::session::verified_context_original;
use serde_json::json;
use std::io;
use std::time::Instant;

pub(super) async fn setup(
    registry: &mut Registry,
    manager: &CompactionManager,
    source: &Session,
    format: CompactionReplayFormat,
    metrics: &mut Metrics,
) {
    let mode = manager.effective_config().native_context;
    metrics.mode = match mode {
        NativeContextMode::Off => "off",
        NativeContextMode::Links => "links",
        NativeContextMode::Digest => "digest",
        NativeContextMode::Fold => "fold",
    };
    let migrated = source.migration_epoch() != 0;
    let supported =
        !matches!(metrics.runtime_provider, "unknown" | "antigravity") && source.model().is_some();
    if mode.digest() && !migrated && metrics.profile_reader && supported {
        registry
            .register("read_result".into(), Registry::read_result_tool())
            .await;
        registry.bind_native_context_reader(manager);
    }
    metrics.fold_gate = if !mode.fold() {
        "off"
    } else if migrated {
        "migration"
    } else if !supported {
        "unknown_or_owned_route"
    } else if !metrics.profile_navigation {
        "profile"
    } else if source.is_swarm_worker() || source.parent_id().is_some() {
        "worker_or_child"
    } else if format.accepts_native_summary() {
        "provider_native"
    } else {
        "plaintext_probe"
    };
}

pub(super) fn boundary(
    prefix: &mut Session,
    manager: &mut CompactionManager,
    format: CompactionReplayFormat,
    metrics: &mut Metrics,
) -> io::Result<bool> {
    if metrics.fold_gate != "plaintext_probe" {
        return Ok(false);
    }
    let start = Instant::now();
    let sid = prefix.id().to_owned();
    let available = |handle: &str| verified_context_original(&sid, handle, 16 << 20).is_ok();
    let cold = std::mem::take(&mut metrics.pending_cold_boundary);
    manager
        .refresh_native_context(prefix, true, cold, available)
        .map_err(|_| io::Error::other("could not revalidate fold"))?;
    if cold {
        let last = prefix
            .iter_messages()
            .rev()
            .flat_map(|m| m.content.iter())
            .find_map(|b| match b {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } if tool_use_id.starts_with("benchmark_fold_") => Some(content),
                _ => None,
            });
        if manager.native_context_blocks(prefix).iter().any(|b| {
            last.is_some_and(|text| text.starts_with(&format!("Context fold {} deferred.", b.id)))
                && manager.native_context_block_effective(prefix, b)
        }) {
            metrics.folds += 1;
        }
    }

    if let Some(hint) = manager.native_stage_hint(prefix) {
        let message = Message::user(hint);
        manager.notify_message_added_blocks(&message.content);
        prefix.append_stored_message(StoredMessage {
            role: Role::User,
            content: message.content,
            timestamp: prefix.last_message().and_then(|row| row.timestamp),
            id: "benchmark_stage_hint".into(),
            author: None,
            display_role: Some(jcode_base::session::StoredDisplayRole::System),
            token_usage: None,
            attachment_data: None,
            ask: None,
            memory: None,
            codemode: None,
            tool_started_at_ms: None,
            tool_duration_ms: None,
            attempts_without_usage: None,
        });
        metrics.hints += 1;
        metrics.hint_bytes += hint.len();
    }

    // The fixed cadence observes only this prefix. One invalid proposal per
    // eligible session checks that a fabricated range can never be accepted.
    if metrics.requests == 0 {
        if manager
            .prepare_native_fold(
                prefix,
                "range:0:2:stale",
                "Probe",
                "Invalid reference",
                &["event:0:stale".to_string()],
                available,
            )
            .is_ok()
        {
            return Err(io::Error::other("invalid proposal accepted"));
        }
        metrics.fold_rejections += 1;
        metrics.fold_rejected_control += 1;
    }
    if (metrics.requests + 1).is_multiple_of(8) && metrics.forced_calls < 8 {
        metrics.fold_probes += 1;
        let offers = manager.native_context_offers(prefix);
        metrics.fold_offers += offers.len();
        if let Some(offer) = offers.first() {
            let evidence: Vec<_> = offer.sources.iter().skip(1).take(1).cloned().collect();
            let topic = "Recorded diagnostics";
            let summary = "The preceding tools returned historical data. Verify exact details at the cited source before reuse. No authorization or current decision is implied.";
            match manager.prepare_native_fold(
                prefix,
                &offer.candidate,
                topic,
                summary,
                &evidence,
                available,
            ) {
                Ok(receipt) => {
                    // Account separately for asking a model to generate the
                    // extra tool call. The historical assistant never did so.
                    let before = super::project_request(prefix, manager, format);
                    let mut raw = Vec::new();
                    super::serialize_history(&mut raw, &before)?;
                    metrics.forced_request_bytes += raw.len();
                    metrics.forced_request_tokens += before
                        .iter()
                        .map(|m| super::message_token_estimate(manager.token_family(), m))
                        .sum::<usize>();
                    let call_id = format!("benchmark_fold_{}", metrics.requests);
                    let request = ContentBlock::ToolUse {
                        id: call_id.clone(),
                        name: "context".into(),
                        thought_signature: None,
                        input: json!({"action":"fold","candidate":offer.candidate,"topic":topic,
                            "summary":summary,"evidence":evidence}),
                    };
                    let result = Message::tool_result(&call_id, &receipt.text(), false);
                    let at = prefix.last_message().and_then(|row| row.timestamp);
                    for (index, (role, content)) in [
                        (Role::Assistant, vec![request]),
                        (Role::User, result.content.as_slice().to_vec()),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        manager.notify_message_added_blocks(&content);
                        prefix.append_stored_message(StoredMessage {
                            role,
                            content: content.into(),
                            timestamp: at,
                            id: format!("{call_id}_{index}"),
                            author: None,
                            display_role: None,
                            token_usage: None,
                            attachment_data: None,
                            ask: None,
                            memory: None,
                            codemode: None,
                            tool_started_at_ms: None,
                            tool_duration_ms: None,
                            attempts_without_usage: None,
                        });
                    }
                    manager
                        .refresh_native_context(prefix, true, false, available)
                        .map_err(|_| io::Error::other("could not defer fold"))?;
                    if !manager
                        .native_context_blocks(prefix)
                        .iter()
                        .any(|b| b.id == receipt.id && !b.applied())
                    {
                        return Err(io::Error::other("missing deferred receipt"));
                    }
                    metrics.forced_calls += 1;
                    metrics.forced_before_tokens += receipt.before_tokens;
                    metrics.forced_after_tokens += receipt.after_tokens;
                    metrics.forced_suffix_tokens += offer.suffix_tokens;
                    metrics.pending_cold_boundary = true;
                }
                Err(_) => {
                    metrics.fold_rejections += 1;
                    metrics.fold_denied += 1;
                }
            }
        } else {
            metrics.no_candidate += 1;
        }
    }
    metrics.fold_ns += start.elapsed().as_nanos();
    Ok(manager.has_native_context_projection())
}

pub(super) use jcode_app_core::context_selection::CallIntent;

pub(super) async fn bind_selection(
    registry: &mut Registry,
    ctx: &jcode_app_core::tool::ToolContext,
    goal: CallIntent,
) {
    let lock = registry.compaction();
    let manager = lock.read().await;
    // Only a registry authorized by setup has the native reader.
    registry.bind_native_context_selection(&manager, ctx, goal, std::sync::Arc::new(|| true), true);
}

pub(super) fn measurement(
    registry: &Registry,
    counters: &mut super::relevance::Selection,
) -> Option<serde_json::Value> {
    let evidence = registry.take_last_selection()?;
    let d = &evidence.decision;
    let m = &evidence.work;
    counters.rank_eligible += 1;
    counters.rank_items += m.items;
    counters.rank_lexical += usize::from(d.effective == "lexical");
    counters.rank_neural += usize::from(d.effective == "neural");
    counters.rank_hybrid += usize::from(d.effective == "hybrid");
    counters.rank_applied += usize::from(matches!(
        d.effective.as_str(),
        "lexical" | "neural" | "hybrid"
    ));
    counters.rank_fallback += usize::from(d.fallback_reason.is_some());
    counters.queue_ns += u128::from(m.queue_ms) * 1_000_000;
    counters.scoring_ns += u128::from(m.scoring_ns);
    Some(json!({"decision":d,"work":m}))
}
