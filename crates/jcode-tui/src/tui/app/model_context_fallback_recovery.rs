//! Provider fallback and context recovery.

use super::*;

// Older daemons append transport details, including private session URLs.
// Match only result transport failures, not uncertain tool receipts.
pub(super) fn hosted_result_unconfirmed(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    !lower.contains("tool outcome unknown")
        && lower
            .split_once(crate::network_retry::HostedTurnStop::Unknown.marker())
            .is_some_and(|(_, detail)| {
                let detail = detail.trim_start();
                detail.starts_with("could not verify original turn result")
                    || detail.starts_with("turn stream interrupted")
                    || detail.starts_with("turn stream ended without a result")
            })
}

impl App {
    /// A terminal receipt outranks any quota or connection error in its detail.
    /// A missing vault login also stops resubmission, without a turn receipt.
    pub(in super::super) fn stop_hosted_resend(
        &mut self,
        stop: Option<crate::network_retry::HostedTurnStop>,
        cause: &str,
    ) {
        use crate::network_retry::HostedTurnStop::*;
        self.cancel_pending_provider_failover("Automatic resend stopped");
        self.clear_pending_fallback_offer();
        self.restore_terminal_remote_retry_input();
        self.clear_pending_remote_retry();
        self.stop_timed_loop();
        self.overnight_auto_poke = None;
        if matches!(stop, Some(RetryBudget | CommittedWork)) {
            // End this dispatch, not the user's preference for future turns.
            crate::tui::app::commands::clear_queued_poke_messages(self);
        } else {
            crate::tui::app::commands::disable_auto_poke(self);
        }
        let notice = match stop {
            Some(CommittedWork) => {
                "The turn made progress. Check completed tools before continuing. The original prompt was not resent."
            }
            Some(RetryBudget) => {
                "The runtime retried the provider. Check completed tools before resending the turn."
            }
            // The compact error already includes the resend warning.
            Some(Unknown) if hosted_result_unconfirmed(cause) => return,
            Some(Unknown) => {
                "The action may still be running or may have completed. Check the session and verify its effects before resending. Nothing was retried automatically."
            }
            Some(Cancelled) | None => return,
        };
        self.push_display_message(DisplayMessage::system(notice.to_string()));
    }
}

impl App {
    /// Attempt automatic compaction and retry when context limit is exceeded.
    /// Returns true if the retry succeeded.
    pub(in super::super) async fn try_auto_compact_and_retry(
        &mut self,
        terminal: &mut DefaultTerminal,
        event_stream: &mut EventStream,
    ) -> bool {
        if self.is_remote || !self.provider.supports_compaction() {
            return false;
        }

        self.push_display_message(DisplayMessage::system(
            "⚠️ Context limit exceeded - auto-compacting and retrying...".to_string(),
        ));

        // Sync any actually observed stream token count without fabricating
        // `self.context_limit` (an upstream route may enforce a smaller window).
        let compaction = self.registry.compaction();
        let compact_started = match compaction.try_write() {
            Ok(mut manager) => {
                let mut provider_messages = self.materialized_provider_messages();
                let before_recovery = provider_messages.clone();
                if let Some(observed_tokens) = self.current_stream_context_tokens() {
                    manager.update_observed_input_tokens(observed_tokens);
                }
                let usage = manager.context_usage_with(&provider_messages);
                if usage > 1.5 {
                    let recovery = match manager
                        .recover_within_budget(&mut provider_messages, |text| {
                            crate::agent::store_recovery_original(self.session.id(), text)
                        }) {
                        Ok(recovery) => recovery,
                        Err(error) => {
                            self.push_display_message(DisplayMessage::error(format!(
                                "Recovery could not store originals: {error:#}"
                            )));
                            return false;
                        }
                    };
                    if recovery.did_anything() {
                        self.persist_recovery_messages(&before_recovery, &provider_messages);
                        self.sync_session_compaction_state_from_manager(&manager);
                        drop(manager);
                        self.reset_state_for_compaction_retry();

                        self.push_display_message(DisplayMessage::system(format!(
                            "{} Retrying...",
                            recovery.summary_line(usage)
                        )));
                        return self.run_compaction_retry_turn(terminal, event_stream).await;
                    }
                    false
                } else {
                    match manager.force_compact_with(&provider_messages, self.provider.clone()) {
                        Ok(()) => true,
                        Err(_) => match manager.hard_compact_with(&provider_messages) {
                            Ok(_) => {
                                self.sync_session_compaction_state_from_manager(&manager);
                                drop(manager);
                                self.reset_state_for_compaction_retry();

                                self.push_display_message(DisplayMessage::system(
                                    "✓ Context compacted (emergency). Retrying...".to_string(),
                                ));
                                return self
                                    .run_compaction_retry_turn(terminal, event_stream)
                                    .await;
                            }
                            Err(_) => false,
                        },
                    }
                }
            }
            Err(_) => false,
        };

        if !compact_started {
            return false;
        }

        // Wait for compaction to finish (up to 60s), reacting to Bus event
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        self.status = ProcessingStatus::RunningTool("compacting context...".to_string());
        let mut bus_rx = Bus::global().subscribe();

        loop {
            if std::time::Instant::now() >= deadline {
                self.push_display_message(DisplayMessage::error(
                    "Auto-compaction timed out.".to_string(),
                ));
                return false;
            }

            // Redraw UI while we wait
            if let Err(error) = terminal.draw(|frame| crate::tui::ui::draw(frame, self)) {
                crate::logging::warn(&format!("Cannot draw compaction progress: {error}"));
                return false;
            }

            let compaction = self.registry.compaction();
            let done = if let Ok(mut manager) = compaction.try_write() {
                let provider_messages = self.materialized_provider_messages();
                if let Some(event) = manager.poll_compaction_event_with(&provider_messages) {
                    self.sync_session_compaction_state_from_manager(&manager);
                    self.handle_compaction_event(event, None);
                    true
                } else {
                    false
                }
            } else {
                false
            };

            if done {
                break;
            }

            // Wait for Bus notification or timeout (instead of sleep-polling)
            let timeout = tokio::time::sleep(Duration::from_secs(1));
            tokio::select! {
                _ = bus_rx.recv() => {}
                _ = timeout => {}
            }
        }

        self.push_display_message(DisplayMessage::system(
            "✓ Context compacted. Retrying...".to_string(),
        ));

        self.reset_state_for_compaction_retry();

        // Retry the turn
        self.run_compaction_retry_turn(terminal, event_stream).await
    }
}
