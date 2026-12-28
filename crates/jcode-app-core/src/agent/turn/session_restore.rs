//! Restoring and persisting an agent session.

use super::*;

enum RestoreMode {
    Persist,
    DeferSave,
    View,
    Relay(Box<RelaySnapshot>),
}

/// A verified transcript whose presence marker this process already claimed.
struct RelaySnapshot {
    session: Session,
    notices: Vec<jcode_agent_runtime::SoftInterruptMessage>,
}

impl Agent {
    pub(crate) fn apply_serverless_check(
        &mut self,
        recovery: &mut crate::serverless_client::continuity::Recovery,
        check: crate::serverless_client::continuity::Check,
    ) -> Result<crate::serverless_client::continuity::Outcome> {
        let _lease = self.claim_runtime_mutation()?;
        anyhow::ensure!(
            self.provider.name() == "serverless",
            "session route changed"
        );
        let outcome = recovery.apply(&mut self.session, check)?;
        if outcome.changed {
            self.reset_mobile_receipts();
            self.seed_compaction_from_session();
        }
        Ok(outcome)
    }

    /// Restore a session by ID (loads from disk)
    pub fn restore_session(&mut self, session_id: &str) -> Result<SessionStatus> {
        self.restore_session_with_working_dir(session_id, None)
    }

    pub(crate) fn restore_session_with_working_dir(
        &mut self,
        session_id: &str,
        working_dir: Option<&str>,
    ) -> Result<SessionStatus> {
        self.restore_session_inner(session_id, working_dir, RestoreMode::Persist)
    }

    /// Restore without persisting. The caller must call
    /// [`Self::persist_restored_session`] once it is off the latency-critical
    /// path: for sessions with multi-MB compaction state that save is a full
    /// snapshot rewrite (0.4-1.6s), and it used to delay the History reply.
    pub(crate) fn restore_session_deferring_save(
        &mut self,
        session_id: &str,
        working_dir: Option<&str>,
    ) -> Result<SessionStatus> {
        self.restore_session_inner(session_id, working_dir, RestoreMode::DeferSave)
    }

    pub(crate) fn restore_relay_snapshot(
        &mut self,
        session: Session,
        reader: &mut crate::serverless_client::continuity::Recovery,
    ) -> Result<SessionStatus> {
        let sid = session.id().to_owned();
        let notices = crate::soft_interrupt_store::passive_snapshot(&sid)?;
        // Last possible check after the authenticated GET, immediately
        // before ownership. Never re-open via load_for_resume or take().
        reader.recheck_relay(&session)?;
        session.claim_relay_presence()?;
        let snapshot = Box::new(RelaySnapshot { session, notices });
        self.restore_session_inner(&sid, None, RestoreMode::Relay(snapshot))
    }

    pub(crate) fn restore_session_for_view(
        &mut self,
        session_id: &str,
        selfdev: bool,
    ) -> Result<SessionStatus> {
        let previous = self.restore_session_inner(session_id, None, RestoreMode::View)?;
        if selfdev && !self.session.is_canary() {
            self.session.set_canary("self-dev");
        }
        Ok(previous)
    }

    pub(super) fn activate_viewed_session_for_turn(&mut self) {
        if std::mem::take(&mut self.attached_for_view) {
            self.session.mark_active_unregistered();
            self.activate_concurrency_tracking();
            self.log_env_snapshot_unsaved("resume");
            self.start_session_hooks("resume");
        }
    }

    /// Persist state recorded by [`Self::restore_session_deferring_save`].
    pub(crate) fn persist_restored_session(&mut self) {
        if self.provider.name() == "serverless"
            && (self.session.relay_storage_changed()
                || crate::server::another_daemon_owns_session(self.session.id()))
        {
            return;
        }
        let start = Instant::now();
        if let Err(err) = self.session.save() {
            logging::error(&format!(
                "Failed to persist resumed session state for {}: {}",
                self.session.id(),
                err
            ));
        }
        logging::info(&format!(
            "[TIMING] restore_session deferred save: session={}, save={}ms",
            self.session.id(),
            start.elapsed().as_millis()
        ));
    }

    fn restore_session_inner(
        &mut self,
        session_id: &str,
        working_dir: Option<&str>,
        mode: RestoreMode,
    ) -> Result<SessionStatus> {
        let restore_start = Instant::now();
        let restore_cpu_start = crate::cpu_time::thread_cpu_ms();
        let load_start = Instant::now();
        let persist = matches!(mode, RestoreMode::Persist);
        let view = matches!(mode, RestoreMode::View);
        let (mut session, relay_notices) = match mode {
            RestoreMode::Relay(snapshot) => (snapshot.session, Some(snapshot.notices)),
            _ => (Session::load_for_resume(session_id)?, None),
        };
        let preclaimed = relay_notices.is_some();
        if let Some(working_dir) = working_dir
            && session.working_dir() != Some(working_dir)
        {
            session.apply_workspace(crate::session::Workspace {
                working_dir: Some(working_dir.to_string()),
                ..session.workspace()
            });
            session.refresh_initial_session_context_message();
        }
        let load_ms = load_start.elapsed().as_millis();
        logging::info(&format!(
            "Restoring session '{}' with {} messages, provider_session_id: {:?}, status: {}",
            session_id,
            session.message_count(),
            session.provider_session_id(),
            session.status().display()
        ));
        let previous_status = session.status().clone();

        let assign_start = Instant::now();
        // A failed load must leave the current Agent and its concurrency lease
        // alive. Close it only after the replacement is ready to install.
        self.mark_closed_for_replacement();
        let close_ms = assign_start.elapsed().as_millis();
        // Restore provider_session_id for Claude CLI session resume
        self.provider_session_id = session.provider_session_id().map(str::to_owned);
        let replaced_session = std::mem::replace(&mut self.session, session);
        drop(replaced_session);
        let swap_ms = assign_start.elapsed().as_millis() - close_ms;
        let lap = Instant::now();
        self.provider.set_session_id(self.session.id());
        let provider_ms = lap.elapsed().as_millis();
        let lap = Instant::now();
        if !self.adopt_recorded_prompt_inputs() {
            self.refresh_agents_md_snapshot();
        }
        let agents_md_ms = lap.elapsed().as_millis();
        let lap = Instant::now();
        self.refresh_profile_tool_policy();
        crate::tool::install_creation_ceiling(
            self.session.id(),
            self.session.tool_allowlist.as_deref(),
        );
        let policy_ms = lap.elapsed().as_millis();
        let assign_ms = assign_start.elapsed().as_millis();
        if assign_ms >= 50 {
            logging::info(&format!(
                "[TIMING] restore_session assign parts: session={session_id}, close={close_ms}ms, swap={swap_ms}ms, provider={provider_ms}ms, agents_md={agents_md_ms}ms, policy={policy_ms}ms"
            ));
        }

        let reset_start = Instant::now();
        self.reset_runtime_state_for_session_change();
        self.attached_for_view = view;
        self.telemetry_session_deferred = self.attached_for_view;
        let restored_soft_interrupts = if let Some(notices) = relay_notices {
            // Keep the backing file until the next ordinary queue snapshot.
            // A late human interrupt is neither removed nor armed by reload.
            let count = notices.len();
            self.soft_interrupt_queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(notices);
            count
        } else {
            self.restore_persisted_soft_interrupts()
        };
        let reset_ms = reset_start.elapsed().as_millis();

        let model_start = Instant::now();
        self.restore_session_model_from_session();
        self.restore_reasoning_effort_from_session();
        self.restore_speed_from_session();
        self.restore_cache_sidecars();
        let model_ms = model_start.elapsed().as_millis();

        let mark_active_start = Instant::now();
        if !self.attached_for_view {
            self.session.mark_active_unregistered();
            if preclaimed {
                self.finish_concurrency_tracking();
                self.activate_concurrency_with_presence(true);
            } else {
                self.begin_concurrency_tracking();
            }
        }
        let mark_active_ms = mark_active_start.elapsed().as_millis();
        self.sync_memory_dedup_state_from_session();

        logging::info(&format!(
            "restore_session: loaded session {} with {} messages, calling seed_compaction",
            session_id,
            self.session.message_count()
        ));
        let compaction_start = Instant::now();
        self.seed_compaction_from_session();
        let compaction_ms = compaction_start.elapsed().as_millis();

        let env_snapshot_start = Instant::now();
        if !self.attached_for_view {
            self.log_env_snapshot_unsaved("resume");
            self.start_session_hooks("resume");
        }
        let env_snapshot_ms = env_snapshot_start.elapsed().as_millis();

        let save_start = Instant::now();
        if persist && let Err(err) = self.session.save() {
            logging::error(&format!(
                "Failed to persist resumed session state for {}: {}",
                session_id, err
            ));
        }
        let save_ms = save_start.elapsed().as_millis();

        logging::info(&format!(
            "[TIMING] restore_session: session={}, messages={}, restored_soft_interrupts={}, load={}ms, assign={}ms, reset={}ms, model={}ms, mark_active={}ms, compaction={}ms, env_snapshot={}ms, save={}ms, total={}ms, cpu={:.0}ms",
            session_id,
            self.session.message_count(),
            restored_soft_interrupts,
            load_ms,
            assign_ms,
            reset_ms,
            model_ms,
            mark_active_ms,
            compaction_ms,
            env_snapshot_ms,
            save_ms,
            restore_start.elapsed().as_millis(),
            crate::cpu_time::thread_cpu_ms() - restore_cpu_start,
        ));
        logging::info(&format!(
            "Session restored: {} messages in session",
            self.session.message_count()
        ));
        Ok(previous_status)
    }
}
