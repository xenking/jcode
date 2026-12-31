use anyhow::Context;
use std::io::Write;
use std::path::Path;

use crate::message::{ContentBlock, Role};
use crate::session::StoredMessage;

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::cli) enum RunFormat {
    Plain,
    Json,
    Ndjson,
}

pub(in crate::cli) struct RunOutput<'a> {
    pub(in crate::cli) format: RunFormat,
    pub(in crate::cli) last_message: Option<&'a Path>,
}

/// Provider id for `jcode run --json`/`--ndjson` output.
///
/// Every direct OpenAI-compatible profile (Ollama, LM Studio, DeepSeek, custom
/// endpoints, ...) runs on the OpenRouter transport, whose `name()` is the
/// fixed slot id `openrouter`. Reporting that attributed purely local runs to
/// a paid third-party aggregator (#804). The session already records the
/// resolved route identity, so prefer it for that slot and leave every other
/// provider's established value unchanged.
pub(super) fn run_report_provider_name(
    provider: &dyn crate::provider::Provider,
    session_provider_key: Option<&str>,
) -> String {
    let name = provider.name();
    if name.eq_ignore_ascii_case("openrouter")
        && let Some(key) = session_provider_key
            .map(str::trim)
            .filter(|key| !key.is_empty())
    {
        return key.to_string();
    }
    name.to_string()
}

pub(super) async fn run_single_message_with_agent(
    agent: &mut crate::agent::Agent,
    provider: std::sync::Arc<dyn crate::provider::Provider>,
    prompt: impl Into<RunPrompt>,
    output: RunOutput<'_>,
) -> Result<()> {
    // A detached dependency can outlive a model turn without holding an
    // in-process activity guard. Keep this CLI continuation alive across the
    // wait too, rather than letting an idle-only runtime replacement lose it.
    // run_once's nested read reservations are deliberately safe.
    let result: Result<()> = async {
        let _runtime_activity = crate::runtime_activity::global().try_enter()?;
        let prompt = prompt.into();
        crate::server::run_unattached_routed(agent, async move |agent, pinned| {
            let provider = if pinned {
                agent.provider_handle()
            } else {
                provider
            };
            let start_index = agent.message_count();
            match output.format {
                RunFormat::Json => {
                    let text =
                        run_single_message_command_capture_with_auto_poke(agent, prompt).await?;
                    let report = RunCommandReport {
                        session_id: agent.session_id().to_string(),
                        provider: run_report_provider_name(
                            provider.as_ref(),
                            agent.session_provider_key().as_deref(),
                        ),
                        model: provider.model(),
                        text,
                        usage: agent.last_usage_report(),
                        run_usage: RunUsage::collect(agent, provider.as_ref(), start_index),
                    };
                    println!("{}", serde_json::to_string_pretty(&report)?);
                }
                RunFormat::Ndjson => {
                    run_single_message_command_ndjson(agent, provider, prompt).await?;
                }
                RunFormat::Plain => {
                    run_single_message_command_plain_with_auto_poke(agent, prompt).await?;
                }
            }
            if let Some(path) = output.last_message {
                write_last_message(path, agent.iter_messages_from(start_index).as_slice())?;
            }
            Ok(())
        })
        .await
    }
    .await
    .map_err(explain_run_error);

    // `Agent::new` and session restore both register this process as the active
    // owner. Unlike the interactive lifecycle, `jcode run` has no later quit
    // path to close the session. Finalize after output has been emitted, while
    // returning the original command result unchanged. This prevents a normal
    // one-shot exit from looking like a stale-PID crash on the next startup
    // (issue #988).
    agent.mark_closed();
    result
}

/// A failover offer is a machine-readable wire string; a one-shot run has no
/// one to ask, so say what is blocked and how to proceed instead.
fn explain_run_error(error: anyhow::Error) -> anyhow::Error {
    let text = format!("{error:#}");
    let Some(prompt) = crate::provider::parse_failover_prompt_message(&text) else {
        return error;
    };
    let reset = match crate::provider::usage_limit_details(&text).and_then(|details| details.reset)
    {
        Some(reset) => format!(", resets {reset}"),
        None => String::new(),
    };
    anyhow::anyhow!(
        "{} is unavailable ({}{reset}). The message was not delivered: jcode run never switches provider on its own. Pass -p/--provider or -m/--model (for example `jcode --resume <id> -p {} run ...`) to continue on another route.",
        prompt.from_label,
        prompt.reason,
        prompt.to_provider,
    )
}

fn write_last_message(path: &Path, messages: &[StoredMessage]) -> Result<()> {
    if let Some(answer) = jcode_session_types::assistant_text::shown_user_response(messages) {
        return write_text(path, answer);
    }
    let text = messages
        .iter()
        .rev()
        .filter(|message| message.role == Role::Assistant)
        .find_map(|message| {
            let text: String = message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            (!text.is_empty()).then_some(text)
        })
        .unwrap_or_else(String::new);
    write_text(path, &text)
}

fn write_text(path: &Path, text: &str) -> Result<()> {
    let result = (|| -> Result<()> {
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut temp = tempfile::NamedTempFile::new_in(directory)?;
        temp.write_all(text.as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist(path)?;
        Ok(())
    })();
    result.with_context(|| format!("Writing last message to {}", path.display()))
}

async fn run_single_message_command_plain_with_auto_poke(
    agent: &mut crate::agent::Agent,
    mut prompt: RunPrompt,
) -> Result<()> {
    let mut next_message = prompt.message;
    let max_turns = run_command_auto_poke_max_turns();
    let mut turns_completed = 0usize;
    let mut confidence_spike_challenged = false;
    let mut gate_digest_delivered = false;
    let mut delivery_budget = todo_followup::RunDeliveryBudget::default();
    let mut incomplete_budget = crate::todo::IncompleteTodoBudget::default();
    loop {
        agent.start_auto_poke_tracking(
            turns_completed > 0 && crate::todo::is_auto_poke_message(&next_message),
        );
        let messages_before = agent.message_count();
        agent
            .run_once_with_attachments(&next_message, std::mem::take(&mut prompt.attachments))
            .await?;
        incomplete_budget.record_turn(run_turn_had_tool_calls(
            agent.iter_messages_since(messages_before),
        ));
        turns_completed += 1;
        if agent.auto_poke_stopped() {
            eprintln!("{}", crate::todo::TOOL_FREE_POKE_NOTICE);
            break;
        }
        let todos = run_todos(agent.session_id());
        if !run_command_auto_poke_enabled() {
            if todos.iter().any(crate::todo::is_incomplete_todo) {
                eprintln!("Auto-poke skipped: auto-poke is off.");
            }
            break;
        }
        let (actionable_todos, dependency_resume) = prepare_run_todo_follow_up(
            crate::background::global(),
            agent.session_id(),
            &todos,
            !run_command_auto_poke_limit_reached(turns_completed, max_turns),
        )
        .await?;
        if let Some(message) = dependency_resume {
            incomplete_budget = crate::todo::IncompleteTodoBudget::default();
            gate_digest_delivered = false;
            next_message = message;
            continue;
        }
        match wait_for_run_swarm_members_live(
            agent.session_id(),
            &todos,
            !run_command_auto_poke_limit_reached(turns_completed, max_turns),
        )
        .await
        {
            RunSwarmWait::Resume(message) => {
                incomplete_budget = crate::todo::IncompleteTodoBudget::default();
                gate_digest_delivered = false;
                next_message = message;
                continue;
            }
            RunSwarmWait::Blocked(members) => {
                eprintln!(
                    "Stopped at the turn limit while swarm member(s) {} are still working.",
                    members.join(", ")
                );
                break;
            }
            RunSwarmWait::Clear => {}
        }
        if todos.iter().any(crate::todo::is_incomplete_todo)
            && !actionable_todos.iter().any(crate::todo::is_incomplete_todo)
        {
            eprintln!("{}", run_blocked_notice(&todos, &run_goals(agent.session_id())?).unwrap_or_else(||
                "Stopped at the turn limit with unfinished todos waiting on background dependencies.".into()
            ));
            break;
        }
        if !incomplete_budget.allow_follow_up(&actionable_todos) {
            eprintln!(
                "We stopped poking after {} attempts without todo progress; unfinished todos remain.",
                crate::todo::INCOMPLETE_TODO_MAX_ATTEMPTS
            );
            break;
        }
        if let Some(delivery) = delivery_budget.follow_up(
            &todos,
            || run_goals(agent.session_id()),
            run_command_auto_poke_limit_reached(turns_completed, max_turns),
        )? {
            match delivery {
                Ok(message) => {
                    eprintln!("Continuing because a requested goal is still undelivered.");
                    next_message = message;
                    continue;
                }
                Err(reason) => {
                    eprintln!("Stopped with an undelivered goal ({reason}).");
                    break;
                }
            }
        }
        let gate_digest = take_run_gate_digest_if_turn_ended(
            agent.session_id(),
            gate_digest_delivered,
            &todos,
            crate::config::config().features.todo_gate_digest,
        );
        match build_run_auto_poke_follow_up_from_todos(
            crate::config::config().features.todo_gate_digest,
            &actionable_todos,
            confidence_spike_challenged,
            gate_digest,
        ) {
            Some(RunAutoPokeFollowUp::GateDigest { message }) => {
                if run_command_auto_poke_limit_reached(turns_completed, max_turns) {
                    if let Some(max_turns) = max_turns {
                        eprintln!(
                            "We stopped poking after {max_turns} turn(s); some quality-review points are still open."
                        );
                    }
                    break;
                }
                gate_digest_delivered = true;
                next_message = message;
                eprintln!(
                    "We asked the agent to double-check this turn's weak points. Set JCODE_RUN_AUTO_POKE=0 to disable."
                );
                continue;
            }
            Some(RunAutoPokeFollowUp::ConfidenceSummary {
                message,
                confidence_spike_challenge,
                ..
            }) => {
                if run_command_auto_poke_limit_reached(turns_completed, max_turns) {
                    if let Some(max_turns) = max_turns {
                        eprintln!(
                            "We stopped poking after {max_turns} turn(s); the agent's completion confidence still needs validation."
                        );
                    }
                    break;
                }
                confidence_spike_challenged |= confidence_spike_challenge;
                next_message = message;
                eprintln!(
                    "Todos are done. Asking the agent for a final confidence check. Set JCODE_RUN_AUTO_POKE=0 to disable."
                );
                continue;
            }
            Some(RunAutoPokeFollowUp::Incomplete { count, message }) => {
                let message = run_actionable_poke_message(message, &todos, &actionable_todos);
                gate_digest_delivered = false;
                if run_command_auto_poke_limit_reached(turns_completed, max_turns) {
                    if let Some(max_turns) = max_turns {
                        eprintln!(
                            "We stopped poking after {max_turns} turn(s); {} todo(s) are still unfinished.",
                            count
                        );
                    }
                    break;
                }
                next_message = message;
                eprintln!(
                    "{count} incomplete todo(s). {}",
                    incomplete_budget.countdown()
                );
            }
            None => break,
        }
    }
    Ok(())
}

async fn run_single_message_command_capture_with_auto_poke(
    agent: &mut crate::agent::Agent,
    mut prompt: RunPrompt,
) -> Result<String> {
    let mut next_message = prompt.message;
    let max_turns = run_command_auto_poke_max_turns();
    let mut outputs = Vec::new();
    let mut turns_completed = 0usize;
    let mut confidence_spike_challenged = false;
    let mut gate_digest_delivered = false;
    let mut delivery_budget = todo_followup::RunDeliveryBudget::default();
    let mut incomplete_budget = crate::todo::IncompleteTodoBudget::default();
    loop {
        agent.start_auto_poke_tracking(
            turns_completed > 0 && crate::todo::is_auto_poke_message(&next_message),
        );
        let messages_before = agent.message_count();
        outputs.push(
            agent
                .run_once_capture_with_attachments(
                    &next_message,
                    std::mem::take(&mut prompt.attachments),
                )
                .await?,
        );
        incomplete_budget.record_turn(run_turn_had_tool_calls(
            agent.iter_messages_since(messages_before),
        ));
        turns_completed += 1;
        if agent.auto_poke_stopped() {
            eprintln!("{}", crate::todo::TOOL_FREE_POKE_NOTICE);
            break;
        }
        let todos = run_todos(agent.session_id());
        if !run_command_auto_poke_enabled() {
            if todos.iter().any(crate::todo::is_incomplete_todo) {
                eprintln!("Auto-poke skipped: auto-poke is off.");
            }
            break;
        }
        let (actionable_todos, dependency_resume) = prepare_run_todo_follow_up(
            crate::background::global(),
            agent.session_id(),
            &todos,
            !run_command_auto_poke_limit_reached(turns_completed, max_turns),
        )
        .await?;
        if let Some(message) = dependency_resume {
            incomplete_budget = crate::todo::IncompleteTodoBudget::default();
            gate_digest_delivered = false;
            next_message = message;
            continue;
        }
        match wait_for_run_swarm_members_live(
            agent.session_id(),
            &todos,
            !run_command_auto_poke_limit_reached(turns_completed, max_turns),
        )
        .await
        {
            RunSwarmWait::Resume(message) => {
                incomplete_budget = crate::todo::IncompleteTodoBudget::default();
                gate_digest_delivered = false;
                next_message = message;
                continue;
            }
            RunSwarmWait::Blocked(members) => {
                outputs.push(format!(
                    "Stopped at the turn limit while swarm member(s) {} are still working.",
                    members.join(", ")
                ));
                break;
            }
            RunSwarmWait::Clear => {}
        }
        if todos.iter().any(crate::todo::is_incomplete_todo)
            && !actionable_todos.iter().any(crate::todo::is_incomplete_todo)
        {
            eprintln!("{}", run_blocked_notice(&todos, &run_goals(agent.session_id())?).unwrap_or_else(||
                "Stopped at the turn limit with unfinished todos waiting on background dependencies.".into()
            ));
            break;
        }
        if !incomplete_budget.allow_follow_up(&actionable_todos) {
            eprintln!(
                "We stopped poking after {} attempts without todo progress; unfinished todos remain.",
                crate::todo::INCOMPLETE_TODO_MAX_ATTEMPTS
            );
            break;
        }
        if let Some(delivery) = delivery_budget.follow_up(
            &todos,
            || run_goals(agent.session_id()),
            run_command_auto_poke_limit_reached(turns_completed, max_turns),
        )? {
            match delivery {
                Ok(message) => {
                    eprintln!("Continuing because a requested goal is still undelivered.");
                    next_message = message;
                    continue;
                }
                Err(reason) => {
                    eprintln!("Stopped with an undelivered goal ({reason}).");
                    break;
                }
            }
        }
        let gate_digest = take_run_gate_digest_if_turn_ended(
            agent.session_id(),
            gate_digest_delivered,
            &todos,
            crate::config::config().features.todo_gate_digest,
        );
        match build_run_auto_poke_follow_up_from_todos(
            crate::config::config().features.todo_gate_digest,
            &actionable_todos,
            confidence_spike_challenged,
            gate_digest,
        ) {
            Some(RunAutoPokeFollowUp::GateDigest { message }) => {
                if run_command_auto_poke_limit_reached(turns_completed, max_turns) {
                    if let Some(max_turns) = max_turns {
                        eprintln!(
                            "We stopped poking after {max_turns} turn(s); some quality-review points are still open."
                        );
                    }
                    break;
                }
                gate_digest_delivered = true;
                next_message = message;
                eprintln!(
                    "We asked the agent to double-check this turn's weak points. Set JCODE_RUN_AUTO_POKE=0 to disable."
                );
                continue;
            }
            Some(RunAutoPokeFollowUp::ConfidenceSummary {
                message,
                confidence_spike_challenge,
                ..
            }) => {
                if run_command_auto_poke_limit_reached(turns_completed, max_turns) {
                    if let Some(max_turns) = max_turns {
                        outputs.push(format!(
                            "We stopped poking after {max_turns} turn(s); the agent's completion confidence still needs validation."
                        ));
                    }
                    break;
                }
                confidence_spike_challenged |= confidence_spike_challenge;
                next_message = message;
                continue;
            }
            Some(RunAutoPokeFollowUp::Incomplete { count, message }) => {
                let message = run_actionable_poke_message(message, &todos, &actionable_todos);
                gate_digest_delivered = false;
                if run_command_auto_poke_limit_reached(turns_completed, max_turns) {
                    if let Some(max_turns) = max_turns {
                        outputs.push(format!(
                            "We stopped poking after {max_turns} turn(s); {} todo(s) are still unfinished.",
                            count
                        ));
                    }
                    break;
                }
                next_message = message;
                eprintln!(
                    "{count} incomplete todo(s). {}",
                    incomplete_budget.countdown()
                );
            }
            None => break,
        }
    }
    Ok(outputs.join("\n\n"))
}

async fn run_single_message_command_ndjson(
    agent: &mut crate::agent::Agent,
    provider: std::sync::Arc<dyn crate::provider::Provider>,
    mut prompt: RunPrompt,
) -> Result<()> {
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
    let run_start = agent.message_count();
    let session_id = agent.session_id().to_string();
    let provider_name =
        run_report_provider_name(provider.as_ref(), agent.session_provider_key().as_deref());
    let mut stdout = std::io::stdout().lock();
    let mut state = NdjsonRunState {
        session_id: Some(session_id.clone()),
        ..NdjsonRunState::default()
    };
    write_json_line(
        &mut stdout,
        &serde_json::json!({
            "type": "start",
            "session_id": session_id,
            "provider": provider_name,
            "model": provider.model(),
        }),
    )?;

    let max_turns = run_command_auto_poke_max_turns();
    let mut next_message = prompt.message;
    let mut result: Result<()> = Ok(());
    let mut turns_completed = 0usize;
    let mut confidence_spike_challenged = false;
    let mut gate_digest_delivered = false;
    let mut delivery_budget = todo_followup::RunDeliveryBudget::default();
    let mut incomplete_budget = crate::todo::IncompleteTodoBudget::default();
    loop {
        agent.start_auto_poke_tracking(
            turns_completed > 0 && crate::todo::is_auto_poke_message(&next_message),
        );
        let messages_before = agent.message_count();
        let turn_result = {
            let mut run_future = std::pin::pin!(agent.run_once_streaming_mpsc(
                &next_message,
                std::mem::take(&mut prompt.attachments),
                None,
                event_tx.clone(),
            ));
            let mut run_result: Option<Result<()>> = None;
            loop {
                tokio::select! {
                    result = &mut run_future, if run_result.is_none() => {
                        run_result = Some(result);
                    }
                    event = event_rx.recv() => {
                        match event {
                            Some(event) => emit_ndjson_event(&mut stdout, &mut state, event)?,
                            None => break,
                        }
                    }
                }
                if run_result.is_some() {
                    while let Ok(event) = event_rx.try_recv() {
                        emit_ndjson_event(&mut stdout, &mut state, event)?;
                    }
                    break;
                }
            }
            run_result.unwrap_or(Ok(()))
        };

        if let Err(err) = turn_result {
            result = Err(err);
            break;
        }
        if let Some(answer) = agent.iter_messages_since(messages_before).and_then(|new| {
            jcode_session_types::assistant_text::shown_user_response(new.as_slice())
        }) {
            state.text.push_str(answer);
        }
        incomplete_budget.record_turn(run_turn_had_tool_calls(
            agent.iter_messages_since(messages_before),
        ));
        turns_completed += 1;
        if agent.auto_poke_stopped() {
            write_json_line(
                &mut stdout,
                &serde_json::json!({"type":"auto_poke_stopped", "session_id":session_id,
                    "reason":"no_tool_calls", "message":crate::todo::TOOL_FREE_POKE_NOTICE}),
            )?;
            break;
        }
        let todos = run_todos(&session_id);
        if !run_command_auto_poke_enabled() {
            if todos.iter().any(crate::todo::is_incomplete_todo) {
                write_json_line(
                    &mut stdout,
                    &serde_json::json!({"type":"auto_poke_stopped", "session_id":session_id, "reason":"disabled"}),
                )?;
            }
            break;
        }
        let (actionable_todos, dependency_resume) = prepare_run_todo_follow_up(
            crate::background::global(),
            &session_id,
            &todos,
            !run_command_auto_poke_limit_reached(turns_completed, max_turns),
        )
        .await?;
        if let Some(message) = dependency_resume {
            incomplete_budget = crate::todo::IncompleteTodoBudget::default();
            gate_digest_delivered = false;
            next_message = message;
            write_json_line(
                &mut stdout,
                &serde_json::json!({
                    "type": "auto_poke_dependency_resolved",
                    "session_id": session_id,
                    "message": next_message,
                }),
            )?;
            continue;
        }
        match wait_for_run_swarm_members_live(
            &session_id,
            &todos,
            !run_command_auto_poke_limit_reached(turns_completed, max_turns),
        )
        .await
        {
            RunSwarmWait::Resume(message) => {
                incomplete_budget = crate::todo::IncompleteTodoBudget::default();
                gate_digest_delivered = false;
                next_message = message;
                write_json_line(
                    &mut stdout,
                    &serde_json::json!({
                        "type": "auto_poke_swarm_resolved",
                        "session_id": session_id,
                        "message": next_message,
                    }),
                )?;
                continue;
            }
            RunSwarmWait::Blocked(members) => {
                write_json_line(
                    &mut stdout,
                    &serde_json::json!({
                        "type": "auto_poke_stopped",
                        "session_id": session_id,
                        "reason": "swarm_members_working",
                        "members": members,
                        "max_turns": max_turns,
                    }),
                )?;
                break;
            }
            RunSwarmWait::Clear => {}
        }
        if todos.iter().any(crate::todo::is_incomplete_todo)
            && !actionable_todos.iter().any(crate::todo::is_incomplete_todo)
        {
            write_json_line(
                &mut stdout,
                &serde_json::json!({
                    "type": "auto_poke_stopped",
                    "session_id": session_id,
                    "reason": if run_user_auth_notice(&todos).is_some() { "requires_user_auth" } else if run_cannot_complete_notice(&todos, &run_goals(&session_id)?).is_some() { "cannot_complete" } else { "turn_limit" },
                    "message": run_blocked_notice(&todos, &run_goals(&session_id)?),
                    "requires_user_auth": todos.iter().any(crate::todo::todo_requires_user_auth),
                    "waiting_on_background": todos.iter().any(|todo| !todo.waiting_on.is_empty()),
                    "max_turns": max_turns,
                }),
            )?;
            break;
        }
        if !incomplete_budget.allow_follow_up(&actionable_todos) {
            writeln!(
                stdout,
                "{}",
                serde_json::json!({
                    "type": "auto_poke_stopped",
                    "reason": "unchanged_todos",
                    "max_attempts": crate::todo::INCOMPLETE_TODO_MAX_ATTEMPTS,
                    "incomplete_todos": todos.iter().filter(|todo| crate::todo::is_incomplete_todo(todo)).count(),
                })
            )?;
            break;
        }
        if let Some(delivery) = delivery_budget.follow_up(
            &todos,
            || run_goals(agent.session_id()),
            run_command_auto_poke_limit_reached(turns_completed, max_turns),
        )? {
            match delivery {
                Ok(message) => {
                    write_json_line(
                        &mut stdout,
                        &serde_json::json!({
                            "type": "auto_poke_goal_delivery", "session_id": session_id, "message": message,
                        }),
                    )?;
                    next_message = message;
                    continue;
                }
                Err(reason) => {
                    write_json_line(
                        &mut stdout,
                        &serde_json::json!({
                            "type": "auto_poke_stopped", "session_id": session_id, "reason": reason,
                        }),
                    )?;
                    break;
                }
            }
        }
        let gate_digest = take_run_gate_digest_if_turn_ended(
            agent.session_id(),
            gate_digest_delivered,
            &todos,
            crate::config::config().features.todo_gate_digest,
        );
        match build_run_auto_poke_follow_up_from_todos(
            crate::config::config().features.todo_gate_digest,
            &actionable_todos,
            confidence_spike_challenged,
            gate_digest,
        ) {
            Some(RunAutoPokeFollowUp::GateDigest { message }) => {
                if run_command_auto_poke_limit_reached(turns_completed, max_turns) {
                    if let Some(max_turns) = max_turns {
                        eprintln!(
                            "We stopped poking after {max_turns} turn(s); some quality-review points are still open."
                        );
                    }
                    break;
                }
                gate_digest_delivered = true;
                next_message = message;
                eprintln!(
                    "We asked the agent to double-check this turn's weak points. Set JCODE_RUN_AUTO_POKE=0 to disable."
                );
                continue;
            }
            Some(RunAutoPokeFollowUp::ConfidenceSummary {
                total_todos,
                message,
                confidence_spike_challenge,
            }) => {
                if run_command_auto_poke_limit_reached(turns_completed, max_turns) {
                    if let Some(max_turns) = max_turns {
                        write_json_line(
                            &mut stdout,
                            &serde_json::json!({
                                "type": "auto_poke_stopped",
                                "session_id": session_id,
                                "completion_confidence_needs_validation": true,
                                "max_turns": max_turns,
                            }),
                        )?;
                    }
                    break;
                }
                confidence_spike_challenged |= confidence_spike_challenge;
                next_message = message;
                write_json_line(
                    &mut stdout,
                    &serde_json::json!({
                        "type": "auto_poke_confidence_summary",
                        "session_id": session_id,
                        "todos": total_todos,
                        "confidence_spike_challenge": confidence_spike_challenge,
                        "message": next_message,
                    }),
                )?;
                continue;
            }
            Some(RunAutoPokeFollowUp::Incomplete { count, message }) => {
                let message = run_actionable_poke_message(message, &todos, &actionable_todos);
                gate_digest_delivered = false;
                if run_command_auto_poke_limit_reached(turns_completed, max_turns) {
                    if let Some(max_turns) = max_turns {
                        write_json_line(
                            &mut stdout,
                            &serde_json::json!({
                                "type": "auto_poke_stopped",
                                "session_id": session_id,
                                "incomplete_todos": count,
                                "max_turns": max_turns,
                            }),
                        )?;
                    }
                    break;
                }
                next_message = message;
                write_json_line(
                    &mut stdout,
                    &serde_json::json!({
                        "type": "auto_poke",
                        "attempt": incomplete_budget.attempts_used(),
                        "attempts_remaining": crate::todo::INCOMPLETE_TODO_MAX_ATTEMPTS.saturating_sub(incomplete_budget.attempts_used()),
                        "session_id": session_id,
                        "incomplete_todos": count,
                        "message": next_message,
                    }),
                )?;
            }
            None => break,
        }
    }

    match result {
        Ok(()) => {
            let report = RunCommandReport {
                session_id,
                provider: provider_name,
                model: provider.model(),
                text: std::mem::take(&mut state.text),
                usage: agent.last_usage_report(),
                run_usage: RunUsage::collect(agent, provider.as_ref(), run_start),
            };
            state.write_done(&mut stdout, &report)
        }
        Err(err) => {
            write_json_line(
                &mut stdout,
                &serde_json::json!({
                    "type": "error",
                    "session_id": session_id,
                    "provider": provider_name,
                    "model": provider.model(),
                    "message": format!("{err:#}"),
                }),
            )?;
            Err(err)
        }
    }
}
