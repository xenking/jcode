//! Cache-preserving reasoning-effort changes on the OpenAI Responses wire.
//!
//! OpenAI documents a `configuration_update` input item for GPT-6 and later:
//! append it before the next user message and keep the request-level
//! `reasoning.effort` at the value the cached prefix was written with. This
//! module owns that timeline. It never edits the stored transcript; the item is
//! injected into the request built for each turn, so a tool callback, a full
//! replay, or a reconnect reproduces the same order.
//!
//! Automatic compaction/truncation cannot be combined with configuration
//! updates, and ChatGPT-plan (subscription) routing rejects the item. Those
//! cases fall back to the top-level effort and report no cache-preserving
//! update, so the miss classifier sees a real top-level change instead of an
//! unproven claim.

use super::*;
use jcode_message_types::{ContentBlock, Message as ChatMessage, Role};

/// A reasoning-effort change delivered as an appended `configuration_update`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AppendedEffortUpdate {
    /// Effort in force before the update, or `None` for the model default.
    pub(super) from: Option<String>,
    /// Effort the request runs at from the appended item onward.
    pub(super) to: String,
}

/// What the next request will send for reasoning effort.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct WireEffortPlan {
    /// Request-level `reasoning.effort`, the value the cache is keyed on.
    pub(super) top_level: Option<String>,
    /// The update appended in this request, when a new user turn applies one.
    pub(super) appended_update: Option<AppendedEffortUpdate>,
    /// `(durable user turn ordinal, effort)` items to insert before that turn.
    pub(super) insertions: Vec<(usize, String)>,
    /// The wire history no longer matches the server's continuation chain
    /// (compaction, model/route change, or a rewritten prefix), so a
    /// `previous_response_id` must not be reused.
    pub(super) reset_continuation: bool,
}

#[derive(Clone, Debug)]
struct EffortChain {
    model: String,
    chatgpt: bool,
    baseline: Option<String>,
    updates: Vec<StoredEffortUpdate>,
    last_user_turns: usize,
    user_prefix_hash: u64,
}

#[derive(Clone, Debug)]
struct StoredEffortUpdate {
    /// One-based ordinal among durable fresh user-text messages.
    user_turns: usize,
    effort: String,
}

/// Provider-owned effort timeline for one cached Responses prefix.
#[derive(Clone, Debug, Default)]
pub(super) struct ResponsesEffortTimeline {
    chain: Option<EffortChain>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct EffortPlanContext<'a> {
    pub(super) messages: &'a [ChatMessage],
    pub(super) model: &'a str,
    pub(super) chatgpt: bool,
    pub(super) compaction_blocked: bool,
    pub(super) desired: Option<&'a str>,
}

impl ResponsesEffortTimeline {
    /// Plan without committing. Used for cache telemetry before the request
    /// reaches the wire; the plan must match what [`Self::plan`] commits.
    pub(super) fn peek(&self, context: EffortPlanContext<'_>) -> WireEffortPlan {
        self.clone().plan(context)
    }

    /// Plan and commit the state for the request about to be built.
    pub(super) fn plan(&mut self, context: EffortPlanContext<'_>) -> WireEffortPlan {
        let turns = durable_user_turns(context.messages);
        let count = turns.len();
        let prefix_hash = user_turns_prefix_hash(&turns, count);
        let supported = !context.chatgpt
            && !context.compaction_blocked
            && model_supports_configuration_update(context.model);

        if !supported {
            // A different route or an incompatible request owns its own cache
            // domain. Start clean when a supported request returns.
            let reset_continuation = self.chain.is_some();
            self.chain = None;
            return WireEffortPlan {
                top_level: context.desired.map(str::to_owned),
                reset_continuation,
                ..WireEffortPlan::default()
            };
        }

        let reset = match self.chain.as_ref() {
            Some(chain) => {
                chain.model != context.model
                    || chain.chatgpt != context.chatgpt
                    || count < chain.last_user_turns
                    || user_turns_prefix_hash(&turns, chain.last_user_turns)
                        != chain.user_prefix_hash
            }
            None => true,
        };
        if reset {
            let reset_continuation = self.chain.is_some();
            let baseline = context.desired.map(str::to_owned);
            self.chain = Some(EffortChain {
                model: context.model.to_owned(),
                chatgpt: context.chatgpt,
                baseline: baseline.clone(),
                updates: Vec::new(),
                last_user_turns: count,
                user_prefix_hash: prefix_hash,
            });
            return WireEffortPlan {
                top_level: baseline,
                reset_continuation,
                ..WireEffortPlan::default()
            };
        }

        let chain = self.chain.as_mut().expect("checked above");
        let mut appended_update = None;
        if count > chain.last_user_turns {
            let last_effective = chain
                .updates
                .last()
                .map(|update| Some(update.effort.clone()))
                .unwrap_or_else(|| chain.baseline.clone());
            if context.desired.map(str::to_owned) != last_effective {
                let Some(to) = context.desired else {
                    // Clearing the effort cannot be expressed as a configuration
                    // update. The top-level value must change, which is a real
                    // cache-key change; never claim it was preserved.
                    chain.baseline = None;
                    chain.updates.clear();
                    chain.last_user_turns = count;
                    chain.user_prefix_hash = prefix_hash;
                    return WireEffortPlan {
                        reset_continuation: true,
                        ..WireEffortPlan::default()
                    };
                };
                chain.updates.push(StoredEffortUpdate {
                    user_turns: count,
                    effort: to.to_owned(),
                });
                appended_update = Some(AppendedEffortUpdate {
                    from: last_effective,
                    to: to.to_owned(),
                });
            }
            chain.last_user_turns = count;
            chain.user_prefix_hash = prefix_hash;
        }

        WireEffortPlan {
            top_level: chain.baseline.clone(),
            appended_update,
            insertions: chain
                .updates
                .iter()
                .map(|update| (update.user_turns, update.effort.clone()))
                .collect(),
            reset_continuation: false,
        }
    }
}

/// GPT-6 and later support `configuration_update`. Codex ids keep their
/// separate Responses contract and do not inherit general GPT capability.
pub(super) fn model_supports_configuration_update(model_id: &str) -> bool {
    let canonical = jcode_provider_core::model_id::canonical(model_id);
    let base = jcode_provider_core::model_id::slash_base(&canonical).to_ascii_lowercase();
    if base.contains("codex") {
        return false;
    }
    let Some(rest) = base.strip_prefix("gpt-") else {
        return false;
    };
    let major: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    major.parse::<u32>().is_ok_and(|major| major >= 6)
}

/// Override the request-level effort with the plan and insert configuration
/// updates before the user turns they apply to.
pub(super) fn apply_to_request(
    request: &mut Value,
    messages: &[ChatMessage],
    plan: &WireEffortPlan,
) {
    match plan.top_level.as_deref() {
        Some(effort) => request["reasoning"] = openai_stream_runtime::reasoning_payload(effort),
        None => {
            if let Some(object) = request.as_object_mut() {
                object.remove("reasoning");
            }
        }
    }

    if plan.insertions.is_empty() {
        return;
    }
    let turns = durable_user_turns(messages);
    let Some(input) = request.get_mut("input").and_then(Value::as_array_mut) else {
        return;
    };
    let mut insertions: Vec<(usize, Value)> = plan
        .insertions
        .iter()
        .filter_map(|(user_turns, effort)| {
            input_index_for_user_turn(input, &turns, messages, *user_turns).map(|index| {
                (
                    index,
                    serde_json::json!({
                        "type": "configuration_update",
                        "reasoning": {"effort": effort},
                    }),
                )
            })
        })
        .collect();
    insertions.sort_by_key(|(index, _)| *index);
    for (offset, (index, item)) in insertions.into_iter().enumerate() {
        input.insert(index + offset, item);
    }
}

#[derive(Clone, Debug)]
struct DurableUserTurn {
    message_index: usize,
    hash: u64,
}

fn durable_user_turns(messages: &[ChatMessage]) -> Vec<DurableUserTurn> {
    messages
        .iter()
        .enumerate()
        .filter(|(_, message)| !message.is_request_only())
        .filter_map(|(message_index, message)| {
            let hash = durable_user_turn_hash(message)?;
            Some(DurableUserTurn {
                message_index,
                hash,
            })
        })
        .collect()
}

/// A real user message on the wire: text/images only, not a tool result and not
/// the dynamic `<system-reminder>` that `complete_split` appends.
fn durable_user_turn_parts<'a>(
    message: &'a ChatMessage,
) -> Option<Vec<(&'static str, &'a str, &'a str)>> {
    if message.role != Role::User {
        return None;
    }
    let mut parts = Vec::new();
    let mut has_text = false;
    for block in &message.content {
        match block {
            ContentBlock::Text { text, .. } => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed.starts_with("<system-reminder>") {
                    return None;
                }
                has_text = true;
                parts.push(("text", text.as_str(), ""));
            }
            ContentBlock::Image { media_type, data } => {
                parts.push(("image", media_type.as_str(), data.as_str()));
            }
            _ => return None,
        }
    }
    has_text.then_some(parts)
}

fn durable_user_turn_hash(message: &ChatMessage) -> Option<u64> {
    let parts = durable_user_turn_parts(message)?;
    Some(jcode_provider_core::fingerprint::stable_hash_json(&parts))
}

fn durable_user_turn_content(message: &ChatMessage) -> Option<Vec<Value>> {
    durable_user_turn_parts(message).map(|parts| {
        parts
            .into_iter()
            .map(|(kind, a, b)| match kind {
                "image" => serde_json::json!({
                    "type": "input_image",
                    "image_url": format!("data:{};base64,{}", a, b),
                }),
                _ => serde_json::json!({"type": "input_text", "text": a}),
            })
            .collect()
    })
}

fn user_turns_prefix_hash(turns: &[DurableUserTurn], count: usize) -> u64 {
    let hashes: Vec<u64> = turns.iter().take(count).map(|turn| turn.hash).collect();
    jcode_provider_core::fingerprint::stable_hash_json(&hashes)
}

fn input_index_for_user_turn(
    input: &[Value],
    turns: &[DurableUserTurn],
    messages: &[ChatMessage],
    user_turns: usize,
) -> Option<usize> {
    let target = turns.get(user_turns.checked_sub(1)?)?;
    let occurrence = turns
        .iter()
        .take(user_turns - 1)
        .filter(|turn| turn.hash == target.hash)
        .count();
    let expected = Value::Array(durable_user_turn_content(
        messages.get(target.message_index)?,
    )?);
    let mut seen = 0;
    for (index, item) in input.iter().enumerate() {
        if item.get("type").and_then(Value::as_str) == Some("message")
            && item.get("role").and_then(Value::as_str) == Some("user")
            && item.get("content") == Some(&expected)
        {
            if seen == occurrence {
                return Some(index);
            }
            seen += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> ChatMessage {
        ChatMessage::user(text)
    }

    fn plan(
        timeline: &mut ResponsesEffortTimeline,
        messages: &[ChatMessage],
        effort: Option<&str>,
        chatgpt: bool,
    ) -> WireEffortPlan {
        timeline.plan(EffortPlanContext {
            messages,
            model: "gpt-6.2-sol",
            chatgpt,
            compaction_blocked: false,
            desired: effort,
        })
    }

    #[test]
    fn gpt_six_and_later_support_configuration_updates() {
        for model in [
            "gpt-6.2-sol",
            "gpt-6.2-astra",
            "gpt-6.1-sol",
            "gpt-6-luna",
            "gpt-7-astra",
            "openai/gpt-6.2-sol[1m]",
        ] {
            assert!(
                model_supports_configuration_update(model),
                "{model} is GPT-6 or later"
            );
        }
        for model in [
            "gpt-5.6-sol",
            "gpt-6.2-sol-codex",
            "gpt-5.4",
            "claude-opus-5-5",
            "gpt-codex",
        ] {
            assert!(
                !model_supports_configuration_update(model),
                "{model} must keep the request-level effort path"
            );
        }
    }

    #[test]
    fn effort_change_waits_for_the_next_user_turn_and_keeps_the_baseline() {
        let mut timeline = ResponsesEffortTimeline::default();
        let first = [user("first")];
        let initial = plan(&mut timeline, &first, Some("xhigh"), false);
        assert_eq!(initial.top_level.as_deref(), Some("xhigh"));
        assert_eq!(initial.appended_update, None);

        // Effort changes during the same turn (a tool callback before the next
        // user message): no update is appended yet and the baseline stays.
        let callback = plan(&mut timeline, &first, Some("high"), false);
        assert_eq!(callback.top_level.as_deref(), Some("xhigh"));
        assert_eq!(callback.appended_update, None);
        assert!(callback.insertions.is_empty());

        let second = [
            user("first"),
            ChatMessage::assistant_text("one"),
            user("second"),
        ];
        let changed = plan(&mut timeline, &second, Some("high"), false);
        assert_eq!(changed.top_level.as_deref(), Some("xhigh"));
        assert_eq!(
            changed.appended_update,
            Some(AppendedEffortUpdate {
                from: Some("xhigh".into()),
                to: "high".into(),
            })
        );
        assert_eq!(changed.insertions, vec![(2, "high".into())]);

        // The acknowledged update is not appended again on the callback or the
        // turn after it.
        let mut callback_messages = second.to_vec();
        callback_messages.push(ChatMessage::assistant_text("two"));
        let callback = plan(&mut timeline, &callback_messages, Some("high"), false);
        assert_eq!(callback.appended_update, None);
        assert_eq!(callback.insertions, vec![(2, "high".into())]);

        let third = [
            user("first"),
            ChatMessage::assistant_text("one"),
            user("second"),
            ChatMessage::assistant_text("two"),
            user("third"),
        ];
        let next = plan(&mut timeline, &third, Some("low"), false);
        assert_eq!(next.top_level.as_deref(), Some("xhigh"));
        assert_eq!(
            next.appended_update,
            Some(AppendedEffortUpdate {
                from: Some("high".into()),
                to: "low".into(),
            })
        );
        assert_eq!(next.insertions, vec![(2, "high".into()), (3, "low".into())]);
    }

    #[test]
    fn unsupported_route_and_compaction_keep_the_top_level_effort_change() {
        let mut timeline = ResponsesEffortTimeline::default();
        let first = [user("first")];
        plan(&mut timeline, &first, Some("xhigh"), false);
        let second = [
            user("first"),
            ChatMessage::assistant_text("one"),
            user("second"),
        ];
        let gated = plan(&mut timeline, &second, Some("high"), true);
        assert_eq!(gated.top_level.as_deref(), Some("high"));
        assert_eq!(gated.appended_update, None);
        assert!(gated.insertions.is_empty());

        let mut timeline = ResponsesEffortTimeline::default();
        plan(&mut timeline, &first, Some("xhigh"), false);
        let gated = timeline.plan(EffortPlanContext {
            messages: &second,
            model: "gpt-5.6-sol",
            chatgpt: false,
            compaction_blocked: false,
            desired: Some("high"),
        });
        assert_eq!(gated.top_level.as_deref(), Some("high"));
        assert_eq!(gated.appended_update, None);
        assert!(gated.insertions.is_empty());
    }

    #[test]
    fn truncated_history_resets_instead_of_misplacing_updates() {
        let mut timeline = ResponsesEffortTimeline::default();
        let first = [
            user("first"),
            ChatMessage::assistant_text("one"),
            user("second"),
        ];
        plan(&mut timeline, &first, Some("xhigh"), false);
        plan(&mut timeline, &first, Some("high"), false);
        let truncated = [
            user("second"),
            ChatMessage::assistant_text("two"),
            user("third"),
        ];
        let reset = plan(&mut timeline, &truncated, Some("high"), false);
        assert_eq!(reset.top_level.as_deref(), Some("high"));
        assert_eq!(reset.appended_update, None);
        assert!(reset.insertions.is_empty());
    }

    #[test]
    fn clears_effort_only_through_a_real_top_level_change() {
        let mut timeline = ResponsesEffortTimeline::default();
        let first = [user("first")];
        plan(&mut timeline, &first, Some("xhigh"), false);
        let second = [
            user("first"),
            ChatMessage::assistant_text("one"),
            user("second"),
        ];
        let cleared = plan(&mut timeline, &second, None, false);
        assert_eq!(cleared.top_level, None);
        assert_eq!(cleared.appended_update, None);
        assert!(cleared.insertions.is_empty());
    }

    #[test]
    fn inserts_before_the_matching_user_turn_even_with_duplicate_text() {
        let messages = [
            user("same"),
            ChatMessage::assistant_text("one"),
            user("same"),
            ChatMessage::assistant_text("two"),
            user("third"),
        ];
        let turns = durable_user_turns(&messages);
        let input = build_responses_input(&messages);
        assert_eq!(
            input_index_for_user_turn(&input, &turns, &messages, 2),
            Some(2),
            "the second duplicate user turn must be selected"
        );
        assert_eq!(
            input_index_for_user_turn(&input, &turns, &messages, 3),
            Some(4)
        );
    }
}
