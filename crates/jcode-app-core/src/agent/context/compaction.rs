use super::*;

use crate::compaction::{CompactionManager, message_token_estimate};
use crate::kv_cache_monitor::{MissReason, cache_domain_miss};
use crate::session::RequestCacheDomain;

const UNFUNDED_COMPACTION: &str =
    "Provider compaction is not admitted for a federated budget seat.";

impl Agent {
    pub(super) fn prepare_compaction_replay(&self) -> Option<(Option<MissReason>, bool)> {
        let allows_inference = self.can_use_unmetered_provider();
        let route_switch = allows_inference
            .then(|| self.request_cache_domain_switch())
            .flatten();
        let starts_background =
            allows_inference && !self.is_swarm_worker() && self.provider.uses_jcode_compaction();
        (route_switch.is_some()
            || self.provider.supports_compaction()
            || self.session.compaction().is_some())
        .then_some((route_switch, starts_background))
    }

    fn may_start_idle_compaction(&self) -> bool {
        !self.is_swarm_worker()
            && self.provider.uses_jcode_compaction()
            && self.can_use_unmetered_provider()
    }
}

/// The outcome of the compaction routing runs before a forced account move.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PreMoveCompaction {
    Compacted {
        before: u64,
        after: u64,
    },
    /// Compaction could not start: nothing to compact, or one already runs.
    Skipped(String),
}

const SWITCHED_ROUTE_COLD_LIMIT: usize = 150_000;

fn cold_route_limit(manager: &crate::compaction::CompactionManager) -> usize {
    manager.token_budget().min(SWITCHED_ROUTE_COLD_LIMIT).min(
        manager
            .resolved_compaction_threshold_tokens()
            .unwrap_or(usize::MAX),
    )
}

fn projected_route_tokens(manager: &CompactionManager, messages: &[Message]) -> usize {
    let family = manager.token_family();
    crate::compaction::estimate_compaction_tokens(
        family,
        None,
        messages
            .iter()
            .map(|message| message_token_estimate(family, message))
            .sum(),
        manager.token_budget(),
    )
}

pub(super) struct SwitchedRouteBudget {
    pub(super) limit: usize,
    pub(super) reduction: Option<(u64, u64)>,
}

fn switch_compaction_detail(
    model: &str,
    reason: MissReason,
    before: u64,
    after: Option<u64>,
) -> String {
    let size = match after {
        Some(after) => format!("~{}K→~{}K", before / 1000, after / 1000),
        None => format!("~{}K", before / 1000),
    };
    let domain = match reason {
        MissReason::ProviderSwitch => "providers",
        MissReason::AccountSwitch => "accounts",
        _ => "models",
    };
    format!(
        "Switching to {model}: compacting {size} before sending (cache is not shared across {domain})"
    )
}

impl Agent {
    pub(super) fn reset_compaction_manager_from_session(
        &self,
        manager: &mut crate::compaction::CompactionManager,
    ) {
        manager.reset();
        manager.set_context_cap_override(self.session.context_cap());
        manager.set_compaction_threshold_override(self.session.compaction_threshold());
        manager.set_active_model(Some(self.provider.name()), Some(&self.provider.model()));
        manager.set_budget(self.provider.context_window());
        // The cold-cache clock must survive the reload that created this
        // manager; otherwise every restored session looks like it never made a
        // request and the cache-expiry shake is skipped on a fully cold prompt.
        manager.seed_last_provider_request_at(self.persisted_last_provider_request_at());
        if (self.provider.name().eq_ignore_ascii_case("anthropic")
            || self.provider.name().eq_ignore_ascii_case("claude"))
            && let Some(previous) = self.session.cache_clock().last_domain.as_ref()
            && cache_domain_miss(&self.request_cache_domain(), previous).is_none()
            && let Some(hit) = crate::cache_keepalive::load_usage(self.session.id())
                .and_then(|usage| usage.last_hit)
            && let Some(at) = chrono::DateTime::from_timestamp_millis(hit.at_ms)
        {
            let model = self.provider.model();
            if model.strip_suffix("[1m]").unwrap_or(&model) == hit.model {
                manager.note_cache_keepalive(at.into());
            }
        }
        if let Some(state) = self.session.compaction() {
            manager.restore_persisted_stored_state_with(&state, &self.session);
        } else {
            manager.seed_restored_stored_messages_with(&self.session);
        }
    }

    pub(super) fn request_cache_domain(&self) -> RequestCacheDomain {
        RequestCacheDomain {
            provider: self.provider.name().into(),
            model: self.provider.model(),
            credential: self.provider.active_resolved_credential(),
            account: self.kv_cache_account_identity(),
        }
    }

    pub(super) fn request_cache_domain_switch(&self) -> Option<MissReason> {
        let stored = self.session.cache_clock().last_domain;
        let legacy;
        let previous = if let Some(domain) = &stored {
            domain
        } else {
            legacy = self.kv_cache_monitor.checkpoint_cache_domain()?;
            &legacy
        };
        // We have no proof a different domain still has this transcript cached.
        cache_domain_miss(&self.request_cache_domain(), previous)
    }

    pub(super) fn route_switch_compaction_notice(&self, event: &CompactionEvent) -> Option<String> {
        if event.trigger != crate::compaction::ROUTE_SWITCH_COMPACTION_TRIGGER {
            return None;
        }
        Some(switch_compaction_detail(
            &self.provider.model(),
            self.request_cache_domain_switch()?,
            event.pre_tokens?,
            event.post_tokens,
        ))
    }

    /// Compacts on the account the session runs on now, while its prompt
    /// cache is warm, and waits for the summary. Routing calls this right
    /// before it moves the session, so the move rewrites only the summary.
    /// Returns what happened: a compaction with the context size before and
    /// after in tokens, or the expected reason it could not start. `Err` is
    /// a compaction that started and failed.
    pub(crate) async fn compact_on_current_account(&mut self) -> Result<PreMoveCompaction> {
        if !self.can_use_unmetered_provider() {
            return Ok(PreMoveCompaction::Skipped(UNFUNDED_COMPACTION.into()));
        }
        let compaction = self.registry.compaction();
        let mut manager = compaction.write().await;
        let before = manager.effective_token_count_with(self.session.provider_messages());
        let provider = self.provider.fork();
        if let Err(reason) = manager.force_compact_with_policy(
            self.session.provider_messages(),
            provider,
            crate::compaction::ManualCompactionPolicy::Standard,
        ) {
            return Ok(PreMoveCompaction::Skipped(reason));
        }
        self.wait_for_request_compaction(&mut manager).await?;
        if let Some(error) = manager.take_compaction_error() {
            anyhow::bail!("compaction before the move failed: {error}");
        }
        let after = manager.effective_token_count_with(self.session.provider_messages());
        Ok(PreMoveCompaction::Compacted {
            before: before as u64,
            after: after as u64,
        })
    }

    pub(super) async fn wait_for_request_compaction(
        &mut self,
        manager: &mut crate::compaction::CompactionManager,
    ) -> Result<()> {
        let started = Instant::now();
        while manager.is_compacting() {
            manager.check_and_apply_compaction_with(self.session.provider_messages());
            if !manager.is_compacting() {
                break;
            }
            anyhow::ensure!(
                !self.is_graceful_shutdown(),
                "Cancelled while reducing cold-cache context"
            );
            anyhow::ensure!(
                started.elapsed() < Duration::from_secs(120),
                "Cold-cache compaction timed out; refusing to resend the oversized prompt"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Ok(())
    }

    pub(super) async fn compact_before_route_switch(
        &mut self,
        manager: &mut crate::compaction::CompactionManager,
        model: &str,
        reason: MissReason,
        supports_archive: bool,
        replay_format: crate::compaction::CompactionReplayFormat,
        event_tx: Option<&crate::stream_batching::BatchingSender>,
    ) -> Result<SwitchedRouteBudget> {
        let target = cold_route_limit(manager);
        // A usage sample describes the old request. The cold route sends a
        // fresh replay, including the archive and retained checkpoint messages.
        let project = |agent: &mut Self, manager: &CompactionManager| {
            let all = agent.session.provider_messages().to_vec();
            let replay = manager.inspect_provider_messages(
                &agent.session,
                &all,
                supports_archive,
                replay_format,
            );
            projected_route_tokens(manager, &Self::bounded_outbound_images(replay.messages))
        };
        let before = project(self, manager);
        if before < target {
            return Ok(SwitchedRouteBudget {
                limit: target,
                reduction: None,
            });
        }

        let detail = switch_compaction_detail(model, reason, before as u64, None);
        logging::info(&detail);
        if let Some(tx) = event_tx {
            let _ = tx.send(ServerEvent::StatusDetail { detail });
        }

        let mut after = before;
        if manager.is_compacting() {
            manager.check_and_apply_compaction_with(self.session.provider_messages());
            if !manager.is_compacting() {
                after = project(self, manager);
            }
        }
        if after >= target {
            manager.start_route_switch_compaction(
                self.session.provider_messages(),
                self.provider.clone(),
                target,
            );
            if manager.is_compacting() {
                if let Err(error) = self.wait_for_request_compaction(manager).await {
                    if self.is_graceful_shutdown() {
                        return Err(error);
                    }
                    logging::warn(&format!("Route-switch compaction did not finish: {error}"));
                }
                after = project(self, manager);
            }
        }
        if after >= target {
            if let Some(error) = manager.take_compaction_error() {
                logging::warn(&format!("Route-switch snapcompact failed: {error}"));
            }
            match manager.hard_compact_for_route_switch(self.session.provider_messages(), target) {
                Ok(_) => after = project(self, manager),
                Err(error) => logging::info(&format!(
                    "Route-switch hard compaction unavailable: {error}"
                )),
            }
        }
        Ok(SwitchedRouteBudget {
            limit: target,
            reduction: (after < before).then_some((before as u64, after as u64)),
        })
    }

    pub(super) fn fit_cold_route_request(
        manager: &CompactionManager,
        messages: &mut Vec<Message>,
        target: usize,
        model: &str,
        event_tx: Option<&crate::stream_batching::BatchingSender>,
    ) -> Result<()> {
        let before = projected_route_tokens(manager, messages);
        if before < target {
            return Ok(());
        }

        let latest_user = messages.iter().rposition(|message| {
            message.role == Role::User
                && !message.is_internal_system_reminder()
                && !message
                    .content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
        });
        let protected = latest_user.unwrap_or_else(|| messages.len().saturating_sub(1));
        let trim = |messages: &mut [Message]| {
            crate::compaction::emergency_truncate_large_payloads(
                messages,
                crate::compaction::EMERGENCY_TOOL_RESULT_MAX_CHARS,
                crate::compaction::EMERGENCY_IMAGE_MAX_CHARS,
            );
        };
        trim(&mut messages[..protected]);
        let mut after = projected_route_tokens(manager, messages);
        if after >= target
            && let Some((_, tail)) = messages[protected..].split_first_mut()
        {
            trim(tail);
            after = projected_route_tokens(manager, messages);
        }
        let budget = manager.token_budget();
        if after >= budget {
            let family = manager.token_family();
            let mut cutoff = 0;
            for message in &messages[..protected] {
                if after < budget {
                    break;
                }
                after = after.saturating_sub(message_token_estimate(family, message));
                cutoff += 1;
            }
            let safe = crate::compaction::safe_compaction_cutoff(messages, cutoff);
            // A tool result can pull the cutoff back. When that fails to free
            // enough room, try skipping the full earlier tool round instead.
            let cutoff = if safe < cutoff {
                crate::compaction::safe_compaction_cutoff(messages, protected).max(safe)
            } else {
                safe
            };
            messages.drain(..cutoff);
            after = projected_route_tokens(manager, messages);
        }

        let fixed = projected_route_tokens(manager, &[]);
        anyhow::ensure!(
            after < budget,
            "{model} cannot fit the remaining request (~{after} tokens; budget {budget}). The retained conversation accounts for ~{} tokens, plus ~{fixed} estimated for the system prompt and tools. Shorten the latest message or switch to a model with a larger context window, then resend.",
            after.saturating_sub(fixed),
        );
        let detail = if after < before {
            format!(
                "Reduced the request to {model} from ~{before} to ~{after} tokens. The full transcript is still saved."
            )
        } else {
            format!(
                "Sending the protected turn to {model} (~{after} tokens). It exceeds the cold-cache target but fits the model budget."
            )
        };
        logging::info(&detail);
        if let Some(tx) = event_tx {
            let _ = tx.send(ServerEvent::StatusDetail { detail });
        }
        Ok(())
    }

    pub(super) fn warn_missing_native_compaction_summary(
        &mut self,
        event_tx: Option<&crate::stream_batching::BatchingSender>,
    ) {
        let detail = format!("⚠ {}", crate::compaction::MISSING_NATIVE_SUMMARY);
        logging::warn(&format!(
            "[compaction] session={}: {detail}",
            self.session.id()
        ));
        self.session
            .record_replay_display_message("system", None, &detail);
        self.persist_session_best_effort("missing native compaction summary warning");
        if let Some(tx) = event_tx {
            let _ = tx.send(ServerEvent::StatusDetail { detail });
        }
    }

    /// Flush an idle session before optional process replacement. Never abandon
    /// a pending compaction or lose a completed summary that has not been polled.
    pub(crate) fn checkpoint_idle_runtime_upgrade(&mut self) -> Result<()> {
        self.poll_compaction_completion_event();
        let compaction = self.registry.compaction();
        let manager = compaction
            .try_read()
            .map_err(|_| anyhow::anyhow!("compaction state is busy"))?;
        anyhow::ensure!(!manager.is_compacting(), "compaction is still running");
        self.session.adopt_compaction(manager.persisted_state());
        self.session.save_prepared()?;
        let pending = self
            .soft_interrupt_queue
            .try_lock()
            .map_err(|_| anyhow::anyhow!("queued input is busy or poisoned"))?;
        crate::server::SessionControlHandle::checkpoint_idle_queue(self.session_id(), &pending)?;
        Ok(())
    }

    pub(super) fn note_compaction_applied(&mut self) {
        crate::cache_keepalive::invalidate(self.session.id());
        self.cache_tracker.reset();
        self.kv_cache_monitor.reset_for_compaction();
        self.tool_lock.unlock_cold();
        self.provider_session_id = None;
        self.session.forget_provider_session();
        self.restore_pinned_skill();
    }

    pub fn poll_compaction_completion_event(&mut self) -> Option<CompactionEvent> {
        let compaction = self.registry.compaction();
        let (event, decisions_updated) = match compaction.try_write() {
            Ok(mut manager) => {
                // Idle checkpoints and global completion notifications visit
                // unrelated agents. Keep their provider caches cold unless there
                // is a task or decision to apply, or an offset to clamp after a
                // rewind.
                let event = if manager.is_compacting()
                    || manager.has_pending_decisions()
                    || manager.compacted_count() > self.session.message_count()
                {
                    manager.poll_compaction_event_with(self.session.provider_messages())
                } else {
                    manager.take_compaction_event()
                };
                let decisions_updated = manager.take_decisions_updated();
                if event.is_some() || decisions_updated {
                    self.sync_session_compaction_state_from_manager(&manager);
                }
                (event, decisions_updated)
            }
            Err(_) => return None,
        };

        if let Some(event) = event.as_ref() {
            self.note_compaction_applied();
            self.record_compaction_divider(event);
        }
        if event.is_some() || decisions_updated {
            self.persist_session_best_effort("compaction completion/enrichment");
        }

        event
    }

    /// The server only calls this while a client is attached and owns no turn.
    pub(crate) fn idle_cache_expiry_at(
        &mut self,
        now: std::time::SystemTime,
    ) -> (bool, Option<CompactionEvent>) {
        if !self.may_start_idle_compaction() {
            return (false, None);
        }
        let compaction = self.registry.compaction();
        let Ok(mut manager) = compaction.try_write() else {
            return (false, None);
        };
        let ttl = self.cache_expiry_ttl_secs(&manager);
        if !manager.claim_idle_cache_expiry(
            now,
            ttl,
            self.session
                .last_cache_expiry_compaction_for()
                .map(Into::into),
        ) {
            return (false, None);
        }
        let boundary = CompactionBoundary::Idle;
        let messages = self.session.provider_messages();
        let target = manager.cache_expiry_request_target(messages, now, ttl);
        let fold_planned =
            target.is_some() && manager.plan_cache_expiry_compaction(messages, now, ttl);
        let fold_instead = self.prefer_cold_cache_fold(&manager, target, fold_planned);
        if let Some((detail, Some(event))) =
            self.maybe_shake_at(&mut manager, now, boundary, fold_instead, fold_planned)
        {
            logging::info(&detail);
            return (false, Some(event));
        }
        (
            self.maybe_cache_expiry_compaction(&mut manager, now, boundary),
            None,
        )
    }

    /// Opportunistic compaction while the session is idle but still waiting.
    ///
    /// The caller owns the definition of "waiting" (a swarm member still
    /// running, a `bg` wait, an `await_members` dependency). This method only
    /// decides whether the context is full enough to fold now, so that the next
    /// user message finds a compacted transcript instead of triggering a
    /// compaction in the middle of its own turn.
    pub fn maybe_idle_precompact(&mut self) -> bool {
        if !self.may_start_idle_compaction() {
            return false;
        }
        let now = std::time::SystemTime::now();
        let compaction = self.registry.compaction();
        let mut manager = match compaction.try_write() {
            Ok(manager) => manager,
            Err(_) => return false,
        };
        let ttl = self.cache_expiry_ttl_secs(&manager);
        if manager.attempted_cache_expiry_compaction()
            || self.cache_expiry_already_compacted(&manager, now, ttl)
        {
            return false;
        }
        let messages = self.session.provider_messages();
        if !manager.plan_idle_precompaction_with(messages, now, ttl) {
            return false;
        }
        let tokens = manager.effective_token_count_with(messages);
        let started = manager.start_idle_precompaction(messages, self.provider.clone());
        if started {
            logging::info(&format!(
                "[compaction] strategy={} tokens_before={} reason=idle_waiting",
                crate::compaction::IDLE_PRECOMPACTION_TRIGGER,
                tokens,
            ));
        }
        started
    }

    /// Whether this agent is currently summarizing in the background.
    ///
    /// The compaction bus events are process-global, so a per-session client
    /// must ask its own agent before painting a running divider.
    pub fn is_compacting_now(&self) -> bool {
        self.registry
            .compaction()
            .try_read()
            .map(|manager| manager.is_compacting())
            .unwrap_or(false)
    }

    pub(crate) fn poll_compaction_status(
        &mut self,
    ) -> (Option<CompactionEvent>, Option<String>, bool) {
        let event = self.poll_compaction_completion_event();
        let compaction = self.registry.compaction();
        match compaction.try_write() {
            Ok(mut manager) => (
                event,
                manager.take_compaction_error(),
                manager.is_compacting(),
            ),
            Err(_) => (event, None, true),
        }
    }

    pub(crate) async fn gateway_continuation_history(&mut self) -> Vec<Message> {
        let compaction = self.registry.compaction();
        let mut manager = compaction.write().await;
        manager.messages_for_continuation_with(self.session.provider_messages())
    }

    pub(super) fn preflight_relay_context(&mut self) {
        let compaction = self.registry.compaction();
        let reason = {
            let Ok(manager) = compaction.try_read() else {
                return;
            };
            let history = self.session.provider_messages();
            if manager.hard_context_usage_with(history) >= crate::compaction::CRITICAL_THRESHOLD {
                crate::compaction::LocalCompactionReason::Critical
            } else if manager.should_compact_with(history) {
                crate::compaction::LocalCompactionReason::Threshold
            } else {
                return;
            }
        };
        let (notice, _) = self.checkpoint_relay(reason);
        logging::info(&format!("Serverless checkpoint (threshold): {notice}"));
    }

    pub(super) fn checkpoint_relay_error(&mut self, message: &str) {
        if self.provider.name() == "serverless"
            && crate::network_retry::hosted_turn_stop(message).is_none()
            && Self::is_context_limit_error(message)
        {
            let (notice, _) =
                self.checkpoint_relay(crate::compaction::LocalCompactionReason::ContextOverflow);
            logging::info(&format!(
                "Serverless checkpoint (context rejection): {notice}"
            ));
        }
    }

    fn checkpoint_relay(
        &mut self,
        reason: crate::compaction::LocalCompactionReason,
    ) -> (String, bool) {
        // A summary through the relay would execute another agent turn.
        let compaction = self.registry.compaction();
        let Ok(mut manager) = compaction.try_write() else {
            return ("Compaction is busy. Try again shortly.".into(), false);
        };
        let dropped = match manager.compact_locally_with(self.session.provider_messages(), reason) {
            Ok(count) => count,
            Err(reason) => return (format!("Cannot compact: {reason}"), false),
        };
        self.sync_session_compaction_state_from_manager(&manager);
        drop(manager);
        self.note_compaction_applied();
        self.persist_session_best_effort("serverless checkpoint");
        (
            format!("Compacted {dropped} earlier messages locally. Full transcript retained."),
            true,
        )
    }

    pub fn request_manual_compaction(&mut self) -> (String, bool) {
        if !self.can_use_unmetered_provider() {
            return (UNFUNDED_COMPACTION.into(), false);
        }
        if self.provider.name() == "serverless" {
            return self.checkpoint_relay(crate::compaction::LocalCompactionReason::Manual);
        }
        if !self.provider.supports_compaction() {
            return (
                "Manual compaction is not available for this provider.".to_string(),
                false,
            );
        }
        let worker = self.is_swarm_worker();
        if worker && let Err(error) = self.enforce_worker_request() {
            return (error.to_string(), false);
        }

        let provider = self.provider.fork();
        let cold = worker && self.request_cache_domain_switch().is_some();
        let messages = self.session.messages_for_provider();
        let compaction = self.registry.compaction();

        match compaction.try_write() {
            Ok(mut manager) => {
                let stats = manager.stats_with(&messages);
                let status_msg = format!(
                    "**Context Status:**\n\
                    • Messages: {} (active), {} (total history)\n\
                    • Token usage: ~{}k (estimate ~{}k) / {}k ({:.1}%)\n\
                    • Has summary: {}\n\
                    • Compacting: {}",
                    stats.active_messages,
                    stats.total_turns,
                    stats.effective_tokens / 1000,
                    stats.token_estimate / 1000,
                    manager.token_budget() / 1000,
                    stats.context_usage * 100.0,
                    if stats.has_summary { "yes" } else { "no" },
                    if stats.is_compacting {
                        "in progress..."
                    } else {
                        "no"
                    }
                );

                use crate::compaction::ManualCompactionPolicy;
                let policy = if worker {
                    ManualCompactionPolicy::Worker {
                        cold_limit: cold.then(|| cold_route_limit(&manager)),
                    }
                } else {
                    ManualCompactionPolicy::Standard
                };
                match manager.force_compact_with_policy(&messages, provider, policy) {
                    Ok(()) => (
                        format!(
                            "{}\n\n📦 **Compacting context** (manual) — summarizing older messages in the background to stay within the context window.\n\
                            The summary will be applied automatically when ready.",
                            status_msg
                        ),
                        true,
                    ),
                    Err(reason) => (
                        format!("{status_msg}\n\n⚠ **Cannot compact:** {reason}"),
                        false,
                    ),
                }
            }
            Err(_) => (
                "⚠ Cannot access compaction manager (lock held)".to_string(),
                false,
            ),
        }
    }

    fn is_context_limit_error(error: &str) -> bool {
        crate::compaction::is_context_limit_error(error)
    }

    /// Best-effort emergency recovery after a context-limit error.
    ///
    /// Performs a synchronous hard compaction and resets provider session state,
    /// allowing the caller to retry the same turn immediately.
    pub(super) fn try_auto_compact_after_context_limit(&mut self, error: &str) -> bool {
        if self.provider.owns_agent_loop()
            || crate::network_retry::hosted_turn_stop(error).is_some()
        {
            return false;
        }
        if crate::provider::openai_request::is_openai_encrypted_content_too_large_error(error)
            && self.try_recover_oversized_openai_native_compaction()
        {
            return true;
        }
        // A provider HTTP 413 ("request too large") is a *byte-size* failure
        // driven by inline base64 images, not a token-context overflow. Token
        // accounting deliberately undercounts images, so ordinary compaction
        // would not shrink the payload and the retry would 413 again. Strip
        // oversized images first.
        if self.try_recover_after_payload_too_large(error) {
            return true;
        }
        if self.try_recover_after_image_rejection(error) {
            return true;
        }
        if !Self::is_context_limit_error(error) {
            return false;
        }
        if !self.provider.supports_compaction() {
            return false;
        }

        let compaction = self.registry.compaction();

        let (dropped, usage_pct) = match compaction.try_write() {
            Ok(mut manager) => {
                let (dropped, usage_pct) = {
                    let all_messages = self.session.provider_messages();
                    let usage_pct = manager.context_usage_with(all_messages) * 100.0;
                    // Preserve the actual observed/estimated token count rather than
                    // overwriting it with `provider.context_window()`: an upstream route
                    // may reject at a smaller limit (e.g. 64k) than the catalog window (1M).
                    let pre_tokens = manager.effective_token_count_with(all_messages) as u64;
                    let dropped = match manager.hard_compact_with(all_messages) {
                        Ok(dropped) => dropped,
                        Err(reason) => {
                            logging::warn(&format!(
                                "Context-limit auto-recovery failed: hard compact failed ({})",
                                reason
                            ));
                            return false;
                        }
                    };
                    let post_tokens = manager.token_estimate_with(all_messages) as u64;
                    self.last_recovery_compaction = Some((pre_tokens, post_tokens, dropped));
                    (dropped, usage_pct)
                };
                self.sync_session_compaction_state_from_manager(&manager);
                (dropped, usage_pct)
            }
            Err(_) => {
                logging::warn("Context-limit auto-recovery skipped: compaction manager lock busy");
                return false;
            }
        };

        self.cache_tracker.reset();
        self.kv_cache_monitor.reset_for_compaction();
        self.tool_lock.unlock_cold();
        self.provider_session_id = None;
        self.session.forget_provider_session();

        logging::warn(&format!(
            "Context limit exceeded; auto-compacted and retrying (dropped {} messages, usage was {:.1}%)",
            dropped, usage_pct
        ));
        crate::runtime_memory_log::emit_event(
            crate::runtime_memory_log::RuntimeMemoryLogEvent::new(
                "auto_compaction_applied",
                "context_limit_auto_compaction",
            )
            .with_session_id(self.session.id().to_owned())
            .with_detail(format!(
                "dropped_messages={dropped},usage_pct={usage_pct:.1}"
            ))
            .force_attribution(),
        );

        true
    }

    /// Client notice for the context-limit auto-recovery that just ran,
    /// carrying its measured before/after token counts.
    pub(super) fn take_recovery_compaction_event(&mut self) -> crate::protocol::ServerEvent {
        let stats = self.last_recovery_compaction.take();
        crate::compaction::compaction_server_event(&crate::compaction::CompactionEvent {
            trigger: "auto_recovery".to_string(),
            method: Some("drop".to_string()),
            pre_tokens: stats.map(|(pre, _, _)| pre),
            post_tokens: stats.map(|(_, post, _)| post),
            tokens_saved: stats.map(|(pre, post, _)| pre.saturating_sub(post)),
            duration_ms: None,
            messages_dropped: stats.map(|(_, _, dropped)| dropped),
            messages_compacted: None,
            summary_chars: None,
            active_messages: None,
        })
    }

    /// Best-effort recovery after a provider HTTP 413 "request too large" error.
    ///
    /// This failure is caused by the serialized request body (dominated by inline
    /// base64 images) exceeding the provider's size cap, which is independent of
    /// the token context window. We strip oversized images from the persisted
    /// transcript, oldest-first, down to a conservative byte budget and reset the
    /// provider session/cache so the caller can retry the same turn immediately.
    fn try_recover_after_payload_too_large(&mut self, error: &str) -> bool {
        if !crate::compaction::is_request_payload_too_large_error(error) {
            return false;
        }

        let stripped = self
            .session
            .strip_oversized_images(crate::compaction::PAYLOAD_IMAGE_CHAR_BUDGET);
        if stripped == 0 {
            logging::warn(
                "Request-too-large recovery skipped: no oversized inline images to strip",
            );
            return false;
        }
        self.reset_after_transcript_image_rewrite();

        logging::warn(&format!(
            "Request body exceeded provider size limit; stripped {} oversized inline image(s) and retrying",
            stripped
        ));
        crate::runtime_memory_log::emit_event(
            crate::runtime_memory_log::RuntimeMemoryLogEvent::new(
                "payload_too_large_recovered",
                "request_payload_too_large",
            )
            .with_session_id(self.session.id().to_owned())
            .with_detail(format!("images_stripped={stripped}"))
            .force_attribution(),
        );

        true
    }

    /// A provider rejected an inline image with a deterministic 400 (bad
    /// media type, undecodable data, a limit jcode does not model). Every
    /// retry would replay the same image, so replace stored images with text
    /// notes and retry once (#1712). The outbound clamp normally prevents
    /// this; this catches provider rules it does not know about.
    fn try_recover_after_image_rejection(&mut self, error: &str) -> bool {
        if !crate::compaction::is_image_rejection_error(error) {
            return false;
        }
        let stripped = self.session.strip_all_images();
        if stripped == 0 {
            return false;
        }
        self.reset_after_transcript_image_rewrite();
        if let Err(err) = self.session.save() {
            logging::warn(&format!(
                "Image-rejection recovery: failed to persist stripped transcript: {err}"
            ));
        }
        logging::warn(&format!(
            "Provider rejected an inline image; replaced {stripped} image(s) with text notes and retrying"
        ));
        crate::runtime_memory_log::emit_event(
            crate::runtime_memory_log::RuntimeMemoryLogEvent::new(
                "image_rejection_recovered",
                "provider_image_rejected",
            )
            .with_session_id(self.session.id().to_owned())
            .with_detail(format!("images_stripped={stripped}"))
            .force_attribution(),
        );
        true
    }

    /// The transcript's images changed; reseed compaction bookkeeping and
    /// reset provider session/cache state so the retry sends the new payload.
    fn reset_after_transcript_image_rewrite(&mut self) {
        let compaction = self.registry.compaction();
        if let Ok(mut manager) = compaction.try_write() {
            let provider_messages = self.session.messages_for_provider();
            manager.reset();
            manager.set_context_cap_override(self.session.context_cap());
            manager.set_compaction_threshold_override(self.session.compaction_threshold());
            manager.set_budget_for_model(
                self.provider.context_window(),
                self.provider.name(),
                &self.provider.model(),
            );
            if let Some(state) = self.session.compaction() {
                manager.restore_persisted_state_with(&state, &provider_messages);
            } else {
                manager.seed_restored_messages_with(&provider_messages);
            }
            self.sync_session_compaction_state_from_manager(&manager);
        }

        self.cache_tracker.reset();
        self.kv_cache_monitor.reset();
        self.tool_lock.unlock();
        self.provider_session_id = None;
        self.session.forget_provider_session();
    }

    fn try_recover_oversized_openai_native_compaction(&mut self) -> bool {
        let compaction = self.registry.compaction();
        let recovered = match compaction.try_write() {
            Ok(mut manager) => {
                if !manager.discard_oversized_openai_native_compaction() {
                    return false;
                }
                self.sync_session_compaction_state_from_manager(&manager);
                true
            }
            Err(_) => {
                logging::warn(
                    "OpenAI native compaction recovery skipped: compaction manager lock busy",
                );
                false
            }
        };

        if !recovered {
            return false;
        }

        self.cache_tracker.reset();
        self.kv_cache_monitor.reset_for_compaction();
        self.tool_lock.unlock_cold();
        self.provider_session_id = None;
        self.session.forget_provider_session();

        logging::warn(
            "OpenAI native compaction payload exceeded provider size limit; discarded native state and retrying with text fallback",
        );
        crate::runtime_memory_log::emit_event(
            crate::runtime_memory_log::RuntimeMemoryLogEvent::new(
                "native_compaction_payload_recovered",
                "openai_encrypted_content_too_large",
            )
            .with_session_id(self.session.id().to_owned())
            .force_attribution(),
        );

        true
    }

    pub(super) fn effective_context_tokens_from_usage(
        &self,
        input_tokens: u64,
        cache_read_input_tokens: Option<u64>,
        cache_creation_input_tokens: Option<u64>,
    ) -> u64 {
        // Shared heuristic (jcode-compaction-core): keeps the compaction
        // manager's observed-token feed consistent with the client-side
        // context display.
        crate::compaction::effective_context_tokens_from_usage(
            self.provider.name(),
            input_tokens,
            cache_read_input_tokens,
            cache_creation_input_tokens,
        )
    }

    pub(super) async fn update_measured_compaction_usage(&mut self, observed: Option<u64>) {
        let compaction = self.registry.compaction();
        let mut manager = compaction.write().await;
        if let Some(observed) = observed
            && (self.provider.uses_jcode_compaction() || self.provider.name() == "serverless")
        {
            if observed == 0 {
                manager.update_observed_input_tokens(0);
                return;
            }
            let estimate = if manager.has_native_context_projection() {
                let format =
                    CompactionReplayFormat::for_route(self.provider.name(), &self.provider.model());
                manager.token_estimate_for_session(&mut self.session, format)
            } else {
                manager.token_estimate_with(self.session.provider_messages())
            };
            let accepted = manager.update_observed_input_tokens_with_estimate(observed, estimate);
            manager.push_token_snapshot(accepted);
        } else {
            manager.clear_observed_input_tokens();
        }
    }

    /// Push an embedding snapshot for the semantic compaction mode.
    /// Called after each assistant turn with a short text snippet.
    /// No-op if the embedding model is unavailable or mode is not semantic.
    pub(super) fn push_embedding_snapshot_if_semantic(&mut self, text: &str) {
        use crate::config::CompactionMode;
        let is_semantic = {
            let compaction = self.registry.compaction();
            compaction
                .try_read()
                .map(|m| m.mode() == CompactionMode::Semantic)
                .unwrap_or(false)
        };
        if !is_semantic {
            return;
        }
        let compaction = self.registry.compaction();
        if let Ok(mut manager) = compaction.try_write() {
            manager.push_embedding_snapshot(text);
        };
    }
}
