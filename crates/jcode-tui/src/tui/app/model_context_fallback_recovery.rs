//! Provider fallback and context recovery.

use super::*;
use crate::auth::account_pool::failover_provider_family;

pub(super) fn hosted_unknown_notice(reason: &str) -> Option<&'static str> {
    use crate::network_retry::{HostedTurnStop::Unknown, hosted_turn_stop};
    use crate::serverless_client::{UNKNOWN_TOOL_OUTCOME, UNVERIFIED};
    if let Some(notice) = hosted_input::busy_notice(reason) {
        return Some(notice);
    }
    let message = reason.trim();
    match message.strip_prefix("Stream error: ").unwrap_or(message) {
        UNVERIFIED => Some("Last turn unverified. Reopen the original chat. Nothing resent."),
        UNKNOWN_TOOL_OUTCOME => {
            Some("No tool result. Check the original workspace before continuing.")
        }
        _ if hosted_result_unconfirmed(reason) => Some(
            "Could not confirm the hosted turn’s result. It may still be running or already finished. Check the session before resending. Jcode did not resend your prompt.",
        ),
        // Only a local receipt can supply an acknowledgement command.
        _ if message.contains("/acknowledge-turn")
            && matches!(hosted_turn_stop(message), Some(Unknown)) =>
        {
            Some("Turn outcome unknown. Check the workspace and reopen the original chat.")
        }
        _ => None,
    }
}

impl App {
    pub(super) fn exhausted_during_turn(&self, method: &str) -> bool {
        jcode_provider_core::route_pool_key(method).is_some_and(|key| {
            self.automatic_failover_targets
                .iter()
                .any(|attempt| attempt.exhausted_account.as_ref() == Some(&key))
        })
    }

    pub(in super::super) const HOSTED_QUOTA_NOTICE: &str = concat!(
        "Jcode received your message, but this account is out of quota. ",
        "Check /account for the reset or use /model to choose a different account, not just a different model."
    );
    pub(in super::super) const HOSTED_COMMITTED_QUOTA_NOTICE: &str = concat!(
        "This account ran out of quota after the turn made progress. ",
        "Check completed tools before continuing. Jcode did not resend the prompt."
    );
    const ACCOUNT_RETRY_TITLE: &str = "Account failover";

    fn failover_notice_index(&self, matches: impl Fn(&DisplayMessage) -> bool) -> Option<usize> {
        self.display_messages
            .iter()
            .enumerate()
            .rev()
            .take_while(|(_, message)| message.role != "user")
            .find_map(|(idx, message)| {
                (message.role == "system" && matches(message)).then_some(idx)
            })
    }

    /// Fold only the spent account's error into the switch notice.
    fn take_failover_cause(&mut self) -> &'static str {
        let end = self
            .failover_notice_index(|message| {
                message.content.starts_with("↪ Switching to ")
                    && message.content.ends_with(" and retrying.")
            })
            .unwrap_or(self.display_messages.len());
        if end < self.display_messages.len() {
            self.remove_display_message(end);
        }
        if self.display_messages[..end].last().is_some_and(|message| {
            message.role == "error"
                && (message.content == Self::HOSTED_QUOTA_NOTICE
                    || jcode_provider_core::is_definitive_usage_exhaustion(&message.content))
        }) {
            self.remove_display_message(end - 1);
            "Usage limit reached. "
        } else {
            ""
        }
    }

    pub(in super::super) fn confirm_serverless_account_failover(&mut self, account: &str) {
        let cause = self.take_failover_cause();
        self.push_display_message(
            DisplayMessage::system(format!("✓ {cause}Switched to account {account}."))
                .with_title(Self::ACCOUNT_RETRY_TITLE),
        );
    }

    /// Only report retrying after the transport accepted the resend. Consume
    /// the marker once so a later manual resend still gets its own notice.
    pub(in super::super) fn finish_account_retry_notice(&mut self, sent: bool) -> bool {
        if !self.is_serverless_session() || self.automatic_failover_targets.is_empty() {
            return false;
        }
        let Some(idx) = self.failover_notice_index(|message| {
            message.title.as_deref() == Some(Self::ACCOUNT_RETRY_TITLE)
        }) else {
            return false;
        };
        let mut content = self.display_messages[idx].content.clone();
        if sent {
            content.push_str(" Retrying.");
        }
        self.replace_display_message_title_and_content(idx, None, content)
    }

    /// The countdown line is only meaningful while the countdown runs. Once the
    /// switch happens (or is canceled), drop it so the transcript keeps just the
    /// outcome rather than how long we waited.
    pub(super) fn fallback_source_method(&self, model: &str) -> String {
        use jcode_provider_core::ResolvedCredential;
        if self.is_remote
            && self.is_serverless_session()
            && !self.remote_session_facts_provisional
            && let Some(family @ ("openai" | "claude")) = self.hosted_family(Some(model))
        {
            let (credential, label) = self.hosted_fallback_account();
            match credential {
                Some(ResolvedCredential::Oauth) => {
                    if let Some(label) = label {
                        let method = format!("{family}-oauth@{label}");
                        if jcode_provider_core::oauth_account_label(&method).is_some() {
                            return method;
                        }
                    }
                }
                Some(ResolvedCredential::ApiKey) => return format!("{family}-api"),
                _ => {}
            }
        }
        self.current_route_api_method().unwrap_or_else(|| {
            crate::logging::debug("No source API method available for failover");
            String::new()
        })
    }

    /// Native providers report their own family. A relay reports the
    /// transport instead, so consult the serving account's method there.
    pub(super) fn same_provider_failover_target(&self, target: &str) -> bool {
        let source =
            failover_provider_family(&self.current_provider_label_for_fallback()).or_else(|| {
                failover_provider_family(
                    &self.fallback_source_method(&self.current_model_for_fallback()),
                )
            });
        source.is_some() && source == failover_provider_family(target)
    }

    pub(in super::super) fn hosted_cause_notice(error: &str) -> Option<String> {
        use crate::network_retry::{HostedTurnStop::*, hosted_turn_stop};
        // Already actionable client notices (such as an unsent draft) keep
        // their exact wording. Only compact a real gateway envelope.
        jcode_provider_core::recovery::hosted_turn_status(error)?;
        let cause = jcode_provider_core::recovery::hosted_cause(error)?;
        let receipt = match hosted_turn_stop(error) {
            Some(Unknown | Cancelled) => return None,
            Some(CommittedWork) => {
                " The turn made progress. Check completed tools before continuing. Jcode did not resend the prompt."
            }
            Some(RetryBudget) | None => "",
        };
        Some(format!("{} {}{receipt}", cause.summary(), cause.action()))
    }

    /// Stop this dispatch, not the user's poke preference for future turns.
    pub(in super::super) fn stop_turn_resend(&mut self) {
        self.cancel_pending_provider_failover("Automatic resend stopped");
        self.clear_pending_fallback_offer();
        self.restore_terminal_remote_retry_input();
        self.clear_pending_remote_retry();
        self.stop_timed_loop();
        self.overnight_auto_poke = None;
        crate::tui::app::commands::clear_queued_poke_messages(self);
    }

    /// A terminal receipt outranks any quota or connection error in its detail.
    /// A missing vault login also stops resubmission, without a turn receipt.
    pub(in super::super) fn stop_hosted_resend(
        &mut self,
        stop: Option<crate::network_retry::HostedTurnStop>,
        cause: &str,
        unknown_explained: bool,
    ) {
        use crate::network_retry::{HostedTurnStop::*, SERVERLESS_RECONNECT_EXHAUSTED};
        let upload_timeout = crate::network_retry::serverless_upload_exhausted(cause);
        // Normal restoration puts the submitted prompt back in an empty
        // composer. Never attach its images to a newer draft. Queued sends
        // also need the held-input path because they are marked as system.
        if upload_timeout
            && self.is_serverless_session()
            && let Some(pending) = self.rate_limit_pending_message.as_mut()
            && (pending.is_system || !self.input.is_empty() || !self.pending_images.is_empty())
        {
            if !pending.is_system
                && let Some(raw) = self.last_submitted_input.take()
            {
                pending.content = raw;
            }
            self.hold_hosted_sends(true);
        }
        self.stop_turn_resend();
        if !matches!(stop, Some(RetryBudget | CommittedWork)) {
            crate::tui::app::commands::disable_auto_poke(self);
        }
        let notice = match stop {
            // The compact notice already explains the completed work.
            Some(CommittedWork)
                if crate::network_retry::committed_hosted_quota_error(cause)
                    || Self::hosted_cause_notice(cause).is_some() =>
            {
                return;
            }
            Some(CommittedWork) => {
                "The turn made progress. Check completed tools before continuing. The original prompt was not resent."
            }
            Some(RetryBudget)
                if upload_timeout || cause.contains(SERVERLESS_RECONNECT_EXHAUSTED) =>
            {
                return;
            }
            Some(RetryBudget) => {
                "The runtime retried the provider. Check completed tools before resending the turn."
            }
            Some(Unknown) if unknown_explained || hosted_unknown_notice(cause).is_some() => return,
            Some(Unknown) => {
                "The action may still be running or may have completed. Check the session and verify its effects before resending. Nothing was retried automatically."
            }
            Some(Cancelled) | None => return,
        };
        self.push_display_message(DisplayMessage::system(notice.to_string()));
    }

    /// The relay names the rejected selection, not a serving credential. Never
    /// promote it to the header or infer permission to leave it from the pool.
    pub(in super::super) fn offer_pinned_quota_retry(
        &mut self,
        source: &str,
        cause: &str,
        payload: Option<super::super::FallbackResendPayload>,
    ) {
        self.stop_turn_resend();
        crate::tui::app::commands::disable_auto_poke(self);
        let pool = crate::auth::account_pool::AccountPool::load();
        let pooled = jcode_provider_core::route_pool_key(source)
            .is_some_and(|key| pool.is_member(&key, true));
        let hint = if pooled
            && crate::config::Config::load()
                .provider
                .same_provider_account_failover
        {
            "Use /model auto-account to allow approved logins for this chat, or choose one with /model."
        } else {
            "Choose a different login with /model or check /account for reset times."
        };
        self.push_turn_notice(
            DisplayMessage::error(format!(
                "The login pinned to this chat is out of quota. {hint}"
            )),
            cause,
        );

        // An observer, old catalog, or system wake has no user request to retry.
        let Some(payload) = payload.filter(|p| !p.is_system) else {
            return;
        };
        let Some(model) = self.remote_provider_model.as_deref() else {
            return;
        };
        let routes = &self.remote_model_options;
        let ranked = jcode_provider_core::rank_fallback_routes(
            routes,
            model,
            "serverless",
            source,
            crate::provider::FallbackPickOptions {
                credential_failure: true,
            },
            &pool.ordered_members(),
        );
        let Some((selection, target_label)) = ranked
            .into_iter()
            .map(|i| &routes[i])
            .filter(|route| {
                route.model == model
                    && route.api_method != source
                    && route.api_method.split_once('@').map(|p| p.0)
                        == source.split_once('@').map(|p| p.0)
                    && !self.exhausted_during_turn(&route.api_method)
            })
            .map(crate::provider::RouteSelection::from_model_route)
            .find_map(|selection| {
                let account = selection.account_label()?;
                if !crate::provider::MultiProvider::is_failover_route_pool_approved(
                    &selection.routed_model_spec(),
                ) {
                    return None;
                }
                let target_label = format!("{} on {account}", selection.model);
                Some((selection, target_label))
            })
        else {
            return;
        };
        self.offer_manual_fallback(selection, target_label, source.into(), Some(payload));
    }

    pub(super) fn offer_manual_fallback(
        &mut self,
        selection: crate::provider::RouteSelection,
        target_label: String,
        from_label: String,
        remote_resend: Option<super::super::FallbackResendPayload>,
    ) {
        // The raw error was already shown by the caller just above this offer,
        // so only name the failed route here instead of echoing the error text
        // a second time.
        let key_label = crate::tui::keybind::fallback_switch_key_label();
        self.push_display_message(DisplayMessage::system(format!(
            "↪ Press {} to switch to {} and resend.",
            key_label, target_label,
        )));
        self.set_status_notice(format!(
            "Press {} to switch to {}",
            key_label, selection.model
        ));
        self.pending_fallback_offer = Some(super::super::PendingFallbackOffer {
            selection,
            target_label,
            from_label,
            remote_resend,
        });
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

        self.run_compaction_retry_turn(terminal, event_stream).await
    }
}
