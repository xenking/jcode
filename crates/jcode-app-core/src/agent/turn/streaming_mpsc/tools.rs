//! The tool phase of a streamed turn: validate the calls the model made, run
//! each with a foreground budget (handing slow ones to the background), and
//! record the results before the next provider request.

use super::*;
use crate::agent::InterruptSignal;
use crate::agent::interrupts::{PostToolInterruptOutcome, SwarmNudge};
use crate::agent::response_recovery::MalformedToolCallInfo;
use crate::agent::tool_handoff::{self, reload_interrupted_tool_result, wait_for_tool_handoff};
use crate::message::ToolDefinition;
use crate::stream_batching::BatchingSender;
use anyhow::Context as _;

/// What the caller's turn loop does after a tool round.
pub(super) enum ToolRoundEnd {
    /// Results are recorded; request the next completion.
    NextRequest,
    /// The turn ended inside the round (cancelled or interrupted by reload).
    TurnOver,
    /// A lone `user_response` Desktop showed answered the turn. Another
    /// request would only make the model restate it.
    Answered,
}

/// Everything one tool round needs from the streaming turn that produced it.
pub(super) struct StreamedToolRound<'a> {
    pub(super) event_tx: &'a BatchingSender,
    pub(super) swarm_nudge: &'a SwarmNudge,
    pub(super) tool_calls: &'a [ToolCall],
    pub(super) sdk_tool_results: &'a mut HashMap<String, (String, bool)>,
    pub(super) assistant_message_id: &'a Option<String>,
    pub(super) trace: bool,
    pub(super) inline_output_tap: bool,
    pub(super) turn_cancel_guard: &'a crate::turn_cancel_registry::ActiveTurnGuard,
    pub(super) tools: &'a [ToolDefinition],
    pub(super) generated_image_contexts: &'a mut Vec<Vec<ContentBlock>>,
    pub(super) consecutive_malformed_tool_rounds: &'a mut u32,
}

struct ForegroundToolAbortGuard(Option<tokio::task::AbortHandle>);

impl Drop for ForegroundToolAbortGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

impl Agent {
    /// Graceful shutdown arrived after the model asked for tools. Answer every
    /// call (the API requires a result for each `tool_use`) without running it.
    pub(super) fn skip_tools_for_shutdown(
        &mut self,
        tool_calls: &[ToolCall],
        turn_cancel_guard: &crate::turn_cancel_registry::ActiveTurnGuard,
    ) -> Result<()> {
        logging::info(&format!(
            "Graceful shutdown - skipping {} tool call(s)",
            tool_calls.len()
        ));
        let content = if turn_cancel_guard.interruption_reason()
            == Some(crate::turn_cancel_registry::TurnInterruptionReason::Reload)
        {
            "[Skipped - server reloading]"
        } else {
            "[Skipped - cancelled by the user]"
        };
        for tc in tool_calls {
            self.add_message(
                Role::User,
                vec![ContentBlock::ToolResult {
                    tool_use_id: tc.id.clone(),
                    content: content.to_string(),
                    is_error: Some(true),
                }],
            );
        }
        self.session.save()?;
        Ok(())
    }

    pub(super) async fn run_boundary_tools(
        &mut self,
        unstarted: &[String],
        swarm_nudge: &SwarmNudge,
        event_tx: &crate::stream_batching::BatchingSender,
        turn_cancel_guard: &crate::turn_cancel_registry::ActiveTurnGuard,
        consecutive_malformed_tool_rounds: &mut u32,
    ) -> Result<ToolRoundEnd> {
        let (assistant_message_id, tool_calls) = self.load_boundary_tools(unstarted)?;
        let tools = self.tool_definitions().await;
        self.run_streamed_tool_round(StreamedToolRound {
            event_tx,
            swarm_nudge,
            tool_calls: &tool_calls,
            sdk_tool_results: &mut HashMap::new(),
            assistant_message_id: &Some(assistant_message_id),
            trace: trace_enabled(),
            inline_output_tap: self.inline_output_tap(),
            turn_cancel_guard,
            tools: &tools,
            generated_image_contexts: &mut Vec::new(),
            consecutive_malformed_tool_rounds,
        })
        .await
    }

    fn load_boundary_tools(&self, unstarted: &[String]) -> Result<(String, Vec<ToolCall>)> {
        let pending = super::reload_resume::pending_tool_uses(&self.session);
        anyhow::ensure!(
            pending.iter().map(|tool| &tool.id).eq(unstarted),
            "boundary checkpoint does not match the pending tool requests"
        );
        let message = pending
            .first()
            .and_then(|tool| self.session.message_at(tool.message_index))
            .context("boundary tool message is missing")?;
        let calls = message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse {
                    id,
                    name,
                    input,
                    thought_signature,
                } if unstarted.contains(id) => Some(ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                    intent: None,
                    thought_signature: thought_signature.clone(),
                }),
                _ => None,
            })
            .collect::<Vec<_>>();
        anyhow::ensure!(
            calls.len() == unstarted.len(),
            "boundary spans multiple tool rounds"
        );
        Ok((message.id.clone(), calls))
    }

    pub(in crate::agent) async fn prepare_round_approvals(
        &self,
        calls: &[ToolCall],
        results: &HashMap<String, (String, bool)>,
        message_id: &str,
    ) -> HashMap<String, crate::tool::mcp_approval::PreparedApproval> {
        if calls.len() < 2 {
            return HashMap::new();
        }
        let mut pending = HashMap::new();
        for call in calls {
            if self.has_urgent_interrupt() {
                break;
            }
            if results.contains_key(&call.id)
                || call.validation_error().is_some()
                || self.validate_tool_allowed(&call.name).is_err()
            {
                continue;
            }
            let ctx = ToolContext {
                session_id: self.session.id().to_owned(),
                message_id: message_id.to_owned(),
                tool_call_id: call.id.clone(),
                working_dir: self.working_dir().map(PathBuf::from),
                stdin_request_tx: self.stdin_request_tx.clone(),
                graceful_shutdown_signal: Some(self.graceful_shutdown.clone()),
                execution_mode: ToolExecutionMode::AgentTurn,
            };
            if let Some(approval) = self
                .registry
                .prepare_mcp_approval(&call.name, &call.input, ctx)
                .await
            {
                pending.insert(call.id.clone(), approval);
            }
        }
        pending
    }

    pub(super) async fn run_streamed_tool_round(
        &mut self,
        round: StreamedToolRound<'_>,
    ) -> Result<ToolRoundEnd> {
        let StreamedToolRound {
            event_tx,
            swarm_nudge,
            tool_calls,
            sdk_tool_results,
            assistant_message_id,
            trace,
            inline_output_tap,
            turn_cancel_guard,
            tools,
            generated_image_contexts,
            consecutive_malformed_tool_rounds,
        } = round;
        // Execute tools and add results
        let tool_count = tool_calls.len();
        let mut malformed_calls: Vec<MalformedToolCallInfo> = Vec::new();
        let mut executed_valid_call = false;
        let mut tool_results_dirty = false;
        let mut answered = false;
        let mut parallel_reads = super::parallel_reads::ParallelReads::default();
        if sdk_tool_results.is_empty() && !self.wait_at_rollout_boundary(tool_calls).await? {
            return Ok(ToolRoundEnd::TurnOver);
        }
        let mut approvals = self
            .prepare_round_approvals(
                tool_calls,
                sdk_tool_results,
                assistant_message_id
                    .as_deref()
                    .unwrap_or_else(|| self.session.id()),
            )
            .await;
        for tool_index in 0..tool_count {
            // === INJECTION POINT C (before): Check for urgent abort before each tool (except first) ===
            if tool_index > 0 && self.has_urgent_interrupt() {
                crate::telemetry::record_user_cancelled();
                // Add tool_results for all remaining skipped tools to maintain valid history
                for skipped_tc in &tool_calls[tool_index..] {
                    self.add_message(
                        Role::User,
                        vec![ContentBlock::ToolResult {
                            tool_use_id: skipped_tc.id.clone(),
                            content: "[Skipped: user interrupted]".to_string(),
                            is_error: Some(true),
                        }],
                    );
                }
                let tools_remaining = tool_count - tool_index;
                let injected = self.inject_soft_interrupts();
                if !injected.is_empty() {
                    for event in
                        Self::build_soft_interrupt_events(injected, "C", Some(tools_remaining))
                    {
                        let _ = event_tx.send(event);
                    }
                    // Add note about skipped tools for the AI. The provider
                    // still reads user text; the display role keeps clients
                    // from presenting a harness notice as a person's prompt.
                    self.add_message_with_display_role(
                        Role::User,
                        vec![ContentBlock::Text {
                            text: jcode_session_types::interruption_notice_text(tools_remaining),
                            cache_control: None,
                        }],
                        Some(crate::session::StoredDisplayRole::InterruptionNotice),
                    );
                }
                self.persist_session_best_effort("streamed tool output");
                break; // Skip remaining tools
            }
            if parallel_reads.is_empty()
                && sdk_tool_results.is_empty()
                && generated_image_contexts.is_empty()
                && !self
                    .wait_at_rollout_boundary(&tool_calls[tool_index..])
                    .await?
            {
                return Ok(ToolRoundEnd::TurnOver);
            }
            if matches!(
                turn_cancel_guard.stop_intent(),
                crate::turn_cancel_registry::StopIntent::FinishNow { .. }
            ) {
                let unstarted = &tool_calls[tool_index..];
                self.refuse_finish_tools(unstarted)?;
                for call in unstarted {
                    let _ = event_tx.send(ServerEvent::ToolDone {
                        memory: None,
                        id: call.id.clone(),
                        name: call.name.clone(),
                        output: super::turn_loop_policy::FINISH_TOOL_REFUSAL.into(),
                        error: Some(super::turn_loop_policy::FINISH_TOOL_REFUSAL.into()),
                        codemode: None,
                        ask: None,
                    });
                }
                break;
            }
            let tc = &tool_calls[tool_index];

            let message_id = assistant_message_id
                .clone()
                .unwrap_or_else(|| self.session.id().to_string());

            if parallel_reads.is_empty() {
                parallel_reads = self
                    .start_parallel_reads(&tool_calls[tool_index..], sdk_tool_results, &message_id)
                    .await;
            }

            if parallel_reads.is_empty()
                && sdk_tool_results.is_empty()
                && generated_image_contexts.is_empty()
                && !self
                    .wait_at_rollout_boundary(&tool_calls[tool_index..])
                    .await?
            {
                return Ok(ToolRoundEnd::TurnOver);
            }

            if let Some(error_msg) = tc.validation_error() {
                malformed_calls.push(MalformedToolCallInfo {
                    name: tc.name.clone(),
                    error: error_msg.clone(),
                });
                logging::warn(&error_msg);
                let _ = event_tx.send(ServerEvent::ToolDone {
                    memory: None,
                    codemode: None,
                    ask: None,
                    id: tc.id.clone(),
                    name: tc.name.clone(),
                    output: error_msg.clone(),
                    error: Some(error_msg.clone()),
                });
                self.add_message(
                    Role::User,
                    vec![ContentBlock::ToolResult {
                        tool_use_id: tc.id.clone(),
                        content: error_msg,
                        is_error: Some(true),
                    }],
                );
                tool_results_dirty = true;
                continue;
            }

            // A call that passed validation is genuinely valid even if
            // the tool itself later fails: it resets the malformed-round
            // bound in handle_malformed_tool_round below.
            executed_valid_call = true;
            self.validate_tool_allowed(&tc.name)?;

            if let Some((sdk_content, sdk_is_error)) = sdk_tool_results.remove(&tc.id) {
                let sdk_content = cap_sdk_tool_content_for_history(&tc.name, sdk_content);
                self.add_message(
                    Role::User,
                    vec![ContentBlock::ToolResult {
                        tool_use_id: tc.id.clone(),
                        content: sdk_content,
                        is_error: if sdk_is_error { Some(true) } else { None },
                    }],
                );
                tool_results_dirty = true;

                // NOTE: No injection here - wait for Point D after all tools

                continue;
            }

            let ctx = ToolContext {
                session_id: self.session.id().to_string(),
                message_id: message_id.clone(),
                tool_call_id: tc.id.clone(),
                working_dir: self.working_dir().map(PathBuf::from),
                stdin_request_tx: self.stdin_request_tx.clone(),
                graceful_shutdown_signal: Some(self.graceful_shutdown.clone()),
                execution_mode: ToolExecutionMode::AgentTurn,
            };

            if trace {
                eprintln!("[trace] tool_exec_start name={} id={}", tc.name, tc.id);
            }

            logging::debug_lazy(|| format!("Tool starting: {}", tc.name));
            crate::session_metrics::record_activity(self.session.id());
            if inline_output_tap {
                // Surface the tool execution on the coordinator's inline
                // viewport immediately: workers spend most wall-clock time
                // here, where no assistant text streams.
                self.inline_output.start_tool(&tc.name, &tc.input);
                self.publish_inline_tail();
            }
            let tool_start = Instant::now();

            // Spawn independently so automatic and Alt+B handoffs keep it running.
            let registry_clone = self.registry.clone();
            let prepared = approvals.remove(&tc.id);
            let tool_name_for_spawn = tc.name.clone();
            let tool_input_for_spawn = tc.input.clone();
            let bash_handoff = crate::tool::BashHandoff::for_tool(&tc.name);
            let bash_handoff_for_tool = bash_handoff.clone();
            let sole_rollout_wait = tc.name == crate::tool::rollout_wait::NAME && tool_count == 1;
            let awaits_owner = crate::tool::applet::awaits_owner_input(&tc.name, &tc.input);
            let wait_for_receipt = self
                .registry
                .execution_requires_receipt(self.session.id(), &tc.name);
            let inline_html_issuer = (tc.name == crate::tool::inline_html::NAME
                && crate::tool::inline_html::enabled(self.session.id()))
            .then(|| self.session.id().to_owned());
            if sole_rollout_wait || awaits_owner {
                self.persist_session_now()?;
            }
            let (tool_handle, started) =
                if let Some((handle, started)) = parallel_reads.take(&tc.id) {
                    (handle, Some(started))
                } else {
                    (
                        crate::runtime_activity::spawn_session(self.session.id(), async move {
                            let execution = crate::tool::mcp_approval::PREPARED.scope(
                                std::cell::RefCell::new(prepared),
                                crate::tool::inline_html::ISSUER.scope(
                                    inline_html_issuer,
                                    tool_handoff::run_tool(
                                        registry_clone,
                                        tool_name_for_spawn,
                                        tool_input_for_spawn,
                                        ctx,
                                        bash_handoff_for_tool,
                                    ),
                                ),
                            );
                            if sole_rollout_wait {
                                crate::tool::rollout_wait::SOLE_CALL
                                    .scope((), execution)
                                    .await
                            } else if awaits_owner {
                                crate::tool::applet::RECOVERABLE_WAIT
                                    .scope((), execution)
                                    .await
                            } else if tool_count == 1 {
                                crate::tool::interactive::MCP_CHECKPOINTABLE
                                    .scope((), execution)
                                    .await
                            } else {
                                execution.await
                            }
                        })
                        .ok_or_else(|| {
                            anyhow::anyhow!("Session transfer in progress; tool not accepted")
                        })?,
                        None,
                    )
                };

            // Reset background signal before waiting
            self.background_tool_signal.reset();

            // All tools share the same default foreground budget, including
            // tools without their own background execution support.
            let bg_signal = if awaits_owner || wait_for_receipt {
                InterruptSignal::new()
            } else {
                self.background_tool_signal.clone()
            };
            let shutdown_signal = self.graceful_shutdown.clone();
            let foreground_budget = tool_handoff::foreground_budget();
            let foreground_limit = tool_handoff::foreground_limit(
                &self.registry,
                &tc.name,
                &tc.input,
                self.session.id(),
                foreground_budget,
            )
            .await;
            let handoff = foreground_limit.map(|budget| {
                started.map_or(budget, |started| budget.saturating_sub(started.elapsed()))
            });
            let allow_reload_handoff = tc.name == "bash";
            let tool_result;
            let mut automatic_background = false;
            let mut tool_handle = tool_handle;
            let mut abort_tool_on_drop = ForegroundToolAbortGuard(Some(tool_handle.abort_handle()));
            let running_tool_guard =
                crate::running_tool_registry::register(self.session_id(), &tc.id, &tc.name);
            tokio::select! {
                biased;
                res = &mut tool_handle => {
                    tool_result = Some(match res {
                        Ok(r) => r,
                        Err(e) => Err(anyhow::anyhow!("Tool task panicked: {}", e)),
                    });
                }
                automatic = wait_for_tool_handoff(&bg_signal, &shutdown_signal, handoff, bash_handoff.as_ref()) => {
                    automatic_background = automatic;
                    if !shutdown_signal.is_set() && let Some(handoff) = &bash_handoff {
                        handoff.request.fire();
                    }
                    if allow_reload_handoff && (!shutdown_signal.is_set() || turn_cancel_guard.interruption_reason() == Some(crate::turn_cancel_registry::TurnInterruptionReason::Reload)) {
                        tool_result = match tokio::time::timeout(
                            tool_handoff::CANCEL_TOOL_GRACE,
                            &mut tool_handle,
                        )
                        .await
                        {
                            Ok(res) => Some(match res {
                                Ok(r) => r,
                                Err(e) => Err(anyhow::anyhow!("Tool task panicked: {}", e)),
                            }),
                            Err(_) if !shutdown_signal.is_set() && cfg!(unix) => {
                                tool_handle.abort();
                                Some(Err(anyhow::anyhow!("Bash did not acknowledge background handoff")))
                            }
                            Err(_) => None,
                        };
                    } else {
                        tool_result = None;
                    }
                }
            };
            drop(running_tool_guard);

            self.unlock_tools_if_needed(&tc.name);
            let tool_elapsed = tool_start.elapsed();
            crate::session_metrics::record_activity(self.session.id());

            if let Some(result) = tool_result {
                // Normal tool completion
                logging::debug_lazy(|| {
                    format!(
                        "Tool finished: {} in {:.2}s",
                        tc.name,
                        tool_elapsed.as_secs_f64()
                    )
                });
                if inline_output_tap {
                    // Update the tool marker in place with duration/error.
                    self.inline_output
                        .finish_tool(tool_elapsed.as_secs_f64(), result.is_err());
                    self.publish_inline_tail();
                }

                match result {
                    Ok(output) => {
                        answered =
                            crate::tool::user_response::round_answer(tool_calls, &output).is_some();
                        let output = self.shape_tool_output_for_history(&tc.name, output);
                        let codemode =
                            crate::tool::codemode_ledger::output_summary(&tc.name, &output);
                        let ask = crate::tool::ask_output_record(&tc.name, &output);
                        let memory = crate::tool::memory_output_display(&tc.name, &output);
                        let mut side_pane_images =
                            tool_output_side_pane_images(&tc.id, &tc.name, &tc.input, &output);
                        let mut blocks = tool_output_to_content_blocks(tc.id.clone(), output);
                        if self.provider.name().eq_ignore_ascii_case("openai")
                            && self.native_deferred_mcp()
                        {
                            crate::provider::openai_request::freeze_deferred_tools(
                                &mut blocks,
                                tools,
                            );
                        }
                        let message_id = self.add_tool_result(
                            blocks,
                            tool_elapsed.as_millis() as u64,
                            codemode.clone(),
                            ask.clone(),
                            memory.clone(),
                        );
                        label_session_images(&self.session, &message_id, 0, &mut side_pane_images);
                        if awaits_owner || !side_pane_images.is_empty() {
                            // RPC readers may load from disk while this turn holds the agent lock.
                            self.persist_session_now()?;
                        }
                        crate::tool::applet::clear_completed_wait(
                            self.session.id(),
                            &tc.id,
                            &tc.name,
                            &tc.input,
                        );
                        let output_text = self
                            .session
                            .last_message()
                            .and_then(|message| {
                                message.content.iter().find_map(|block| match block {
                                    ContentBlock::ToolResult {
                                        tool_use_id,
                                        content,
                                        ..
                                    } if tool_use_id == &tc.id => {
                                        // The gateway relay feeds ToolDone back into provider history.
                                        // Keep its raw result and preserve existing todo card behavior.
                                        if tc.name != "todo"
                                            && jcode_serverless::gateway::live_event_reporter()
                                                .is_some()
                                        {
                                            Some(content.clone())
                                        } else {
                                            Some(
                                                crate::session::tool_result_for_display(
                                                    self.session.id(),
                                                    &tc.name,
                                                    &tc.input,
                                                    content,
                                                )
                                                .into_owned(),
                                            )
                                        }
                                    }
                                    _ => None,
                                })
                            })
                            .unwrap_or_else(|| {
                                crate::logging::debug(
                                    "Tool finished without a matching display result",
                                );
                                String::new()
                            });
                        let _ = event_tx.send(ServerEvent::ToolDone {
                            codemode,
                            ask,
                            memory,
                            id: tc.id.clone(),
                            name: tc.name.clone(),
                            output: output_text,
                            error: None,
                        });
                        self.emit_tool_token_usage(event_tx, &tc.id);

                        if !side_pane_images.is_empty() {
                            logging::info(&format!(
                                "SidePaneImages: emitting {} image(s) from tool '{}' (session={})",
                                side_pane_images.len(),
                                tc.name,
                                self.session.id()
                            ));
                            let _ = event_tx.send(ServerEvent::SidePaneImages {
                                session_id: self.session.id().to_string(),
                                images: side_pane_images,
                            });
                        }
                        tool_results_dirty = true;
                    }
                    Err(mut e) => {
                        let codemode = crate::tool::codemode_ledger::error_summary(&e);
                        let (error_msg, blocks) = tool_error_result(&tc.id, &mut e);
                        let _ = event_tx.send(ServerEvent::ToolDone {
                            codemode: codemode.clone(),
                            ask: None,
                            memory: None,
                            id: tc.id.clone(),
                            name: tc.name.clone(),
                            output: error_msg.clone(),
                            error: Some(error_msg.clone()),
                        });

                        self.add_tool_result(
                            blocks,
                            tool_elapsed.as_millis() as u64,
                            codemode,
                            None,
                            None,
                        );
                        self.emit_tool_token_usage(event_tx, &tc.id);
                        if awaits_owner {
                            self.persist_session_now()?;
                            crate::tool::applet::clear_completed_wait(
                                self.session.id(),
                                &tc.id,
                                &tc.name,
                                &tc.input,
                            );
                        }
                        if e.is::<crate::tool::remote_exec::UnknownToolOutcome>() {
                            self.checkpoint_stopped_tools()?;
                            return Err(e);
                        }
                        tool_results_dirty = true;
                    }
                }
            } else if self.is_graceful_shutdown() {
                let is_reload = turn_cancel_guard.interruption_reason()
                    == Some(crate::turn_cancel_registry::TurnInterruptionReason::Reload);
                logging::info(&format!(
                    "Tool '{}' interrupted by {} after {:.1}s",
                    tc.name,
                    if is_reload {
                        "server reload"
                    } else {
                        "user cancellation"
                    },
                    tool_elapsed.as_secs_f64()
                ));
                tool_handle.abort();

                // Leave the real tool_use unanswered: recovery runs the same
                // replay-safe call before calling the model. A placeholder result would
                // acknowledge it and make it disappear from the resume plan.
                if is_reload
                    && self
                        .reload_replay_safe(&tc.name, &tc.input, &message_id, &tc.id)
                        .await
                {
                    self.session.save()?;
                    return Ok(ToolRoundEnd::TurnOver);
                }

                let (interrupted_msg, is_error) = if is_reload {
                    reload_interrupted_tool_result(tc, tool_elapsed.as_secs_f64())
                } else {
                    (
                        format!(
                            "[Tool '{}' cancelled by the user after {:.1}s]",
                            tc.name,
                            tool_elapsed.as_secs_f64()
                        ),
                        true,
                    )
                };

                // An owner wait interrupted by reload is still pending, not a
                // completed decision. Keep its durable marker for recovery
                // but do not publish a false ToolDone to live clients.
                if !(is_reload && awaits_owner) {
                    let _ = event_tx.send(ServerEvent::ToolDone {
                        memory: None,
                        codemode: None,
                        ask: None,
                        id: tc.id.clone(),
                        name: tc.name.clone(),
                        output: interrupted_msg.clone(),
                        error: if is_error {
                            Some(
                                if is_reload {
                                    "interrupted by reload"
                                } else {
                                    "cancelled by the user"
                                }
                                .to_string(),
                            )
                        } else {
                            None
                        },
                    });
                }

                self.add_message_with_duration(
                    Role::User,
                    vec![ContentBlock::ToolResult {
                        tool_use_id: tc.id.clone(),
                        content: interrupted_msg,
                        is_error: Some(is_error),
                    }],
                    Some(tool_elapsed.as_millis() as u64),
                );
                self.emit_tool_token_usage(event_tx, &tc.id);
                self.persist_session_now()?;
                if !is_reload {
                    crate::tool::applet::clear_completed_wait(
                        self.session.id(),
                        &tc.id,
                        &tc.name,
                        &tc.input,
                    );
                }

                // Add results for any remaining tools too
                for remaining_tc in &tool_calls[(tool_index + 1)..] {
                    if is_reload
                        && self
                            .reload_replay_safe(
                                &remaining_tc.name,
                                &remaining_tc.input,
                                &message_id,
                                &remaining_tc.id,
                            )
                            .await
                    {
                        continue;
                    }
                    self.add_message(
                        Role::User,
                        vec![ContentBlock::ToolResult {
                            tool_use_id: remaining_tc.id.clone(),
                            content: if is_reload {
                                "[Skipped - server reloading]"
                            } else {
                                "[Skipped - cancelled by the user]"
                            }
                            .to_string(),
                            is_error: Some(true),
                        }],
                    );
                }
                self.session.save()?;
                return Ok(ToolRoundEnd::TurnOver);
            } else {
                // Foreground budget expired or user pressed Alt+B.
                logging::info(&format!(
                    "Tool '{}' moved to background after {:.1}s",
                    tc.name,
                    tool_elapsed.as_secs_f64()
                ));

                let reason = if automatic_background {
                    tool_handoff::automatic_handoff_reason(
                        foreground_limit.unwrap_or(std::time::Duration::ZERO),
                    )
                } else {
                    "by the user".to_string()
                };
                let mut bg_msg = tool_handoff::adopt_tool_call(
                    &tc.name,
                    tool_handoff::handoff_display_name(&tc.input),
                    self.session.id(),
                    &tc.id,
                    &reason,
                    tool_handle,
                )
                .await;
                abort_tool_on_drop.0 = None;
                self.dedup_background_guidance(&mut bg_msg);

                let _ = event_tx.send(ServerEvent::ToolDone {
                    memory: None,
                    codemode: None,
                    ask: None,
                    id: tc.id.clone(),
                    name: tc.name.clone(),
                    output: bg_msg.clone(),
                    error: None,
                });

                self.add_message_with_duration(
                    Role::User,
                    vec![ContentBlock::ToolResult {
                        tool_use_id: tc.id.clone(),
                        content: bg_msg,
                        is_error: None,
                    }],
                    Some(tool_elapsed.as_millis() as u64),
                );
                self.emit_tool_token_usage(event_tx, &tc.id);
                self.session.save()?;

                self.background_tool_signal.reset();
            }

            // NOTE: We do NOT inject between tools (non-urgent) because that would
            // place user text between tool_results, which may violate API constraints.
            // All non-urgent injection happens at Point D after all tools are done.
        }

        if tool_results_dirty {
            self.session.save()?;
        }

        if !generated_image_contexts.is_empty() {
            for blocks in generated_image_contexts.drain(..) {
                self.add_message(Role::User, blocks);
            }
            self.session.save()?;
        }

        // Bounded recovery for repeated malformed tool calls (e.g. a
        // model emitting null arguments): correct with the expected
        // schema, then end the turn with an actionable error instead of
        // retrying the same malformed round forever. Mirrors the blocking
        // loop (turn_loops.rs) via the shared helper.
        self.handle_malformed_tool_round(
            &malformed_calls,
            executed_valid_call,
            consecutive_malformed_tool_rounds,
            tools,
        )?;

        if answered {
            // Like a turn that ends without tool calls: only input the user
            // queued meanwhile earns another request (point B semantics).
            let injected = self.inject_soft_interrupts();
            if injected.is_empty() {
                return Ok(ToolRoundEnd::Answered);
            }
            for event in Self::build_soft_interrupt_events(injected, "B", None) {
                let _ = event_tx.send(event);
            }
            return Ok(ToolRoundEnd::NextRequest);
        }

        // === INJECTION POINT D: All tools done, before next API call ===
        // This is the safest point for non-urgent injection since all tool_results
        // have been added and the conversation is in a valid state.
        if let PostToolInterruptOutcome::SoftInterrupt { injected, point } =
            self.take_post_tool_soft_interrupt(swarm_nudge, tools)
        {
            for event in Self::build_soft_interrupt_events(injected, point, None) {
                let _ = event_tx.send(event);
            }
        }
        Ok(ToolRoundEnd::NextRequest)
    }
}
