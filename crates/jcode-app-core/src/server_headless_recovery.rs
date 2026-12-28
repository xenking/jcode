//! Startup restoration of headless sessions.

use super::*;

impl Server {
    pub(super) async fn recover_headless_sessions_on_startup(
        &self,
    ) -> recovery_owner::RecoveryPass {
        // Relays share JCODE_HOME with local daemons but never resume their
        // workers. Leave transcripts and pending intents to the owning daemon
        // instead of publishing unrelated agents before deciding to skip them.
        if self.handles.provider.name() == "serverless" {
            return recovery_owner::RecoveryPass::default();
        }
        let recovery = recovery_owner::RecoveryOwner::for_socket(&self.handles, &self.socket_path);
        match jcode_base::worker_budget::reset_after_restart() {
            Ok(0) => {}
            Ok(count) => crate::logging::info(&format!(
                "Stopped the runtime meter of {count} worker(s) the previous daemon left running"
            )),
            Err(error) => {
                crate::logging::warn(&format!("Could not reset worker runtime meters: {error:#}"))
            }
        }
        // Migrate legacy snapshots into the same durable owner. An existing
        // record, including Stop/superseded tombstones, is authoritative.
        let Some(current_reload_id) = recent_reload_state(Duration::from_secs(600))
            .filter(|state| state.pid == std::process::id())
            .map(|state| state.request_id)
        else {
            // A reload or rollout exec keeps the daemon's pid. Any other start
            // follows a stop, a kill or a crash, and the owner's recorded
            // intent says which: an owner stop ends those turns for good, while
            // a kill from anything else (logout, OS force-quit) leaves the turns
            // its SIGTERM handler recorded to continue without a client.
            return self.recover_after_unattended_exit(&recovery).await;
        };
        if let Some(delay) = startup_headless_recovery_test_delay() {
            tokio::time::sleep(delay).await;
        }
        for session_id in &self.running_before_restart {
            if crate::turn_activity::session_is_stopped(session_id) {
                continue;
            }
            if crate::server::harness_listener::federation::spawn::is_hosted_seat_session(
                session_id,
            ) {
                recovery
                    .finish_unstarted_headless(session_id, "waiting", None)
                    .await;
                continue;
            }
            // Stop/superseded tombstones stay authoritative. A consumed continuation
            // from an earlier reload does not cover a turn the daemon died in later.
            if let Some(record) = reload_recovery::peek_for_session(session_id)
                .ok()
                .flatten()
                .filter(|record| !record.status.is_consumed())
            {
                if !record.status.needs_admission() {
                    recovery
                        .finish_unstarted_headless(session_id, "stopped", None)
                        .await;
                }
                continue;
            }
            let Ok(session) = crate::session::Session::load(session_id) else {
                recovery
                    .finish_unstarted_headless(
                        session_id,
                        "crashed",
                        Some("Cannot load the worker transcript".into()),
                    )
                    .await;
                continue;
            };
            if session.has_serverless_route() {
                recovery
                    .finish_unstarted_headless(session_id, "waiting", None)
                    .await;
                continue;
            }
            let (owner_live, headless) = {
                let coordinators = self.handles.swarm_state.coordinators.read().await.clone();
                let members = self.handles.swarm_state.members.read().await;
                let Some(member) = members.get(session_id) else {
                    continue;
                };
                (
                    worker_has_live_coordinator(
                        member,
                        &members,
                        &coordinators,
                        &self.live_before_restart,
                        self.swarm_restore_completed_at,
                    ),
                    member.is_headless,
                )
            };
            if crate::agent::last_turn_message_for_recovery(session.iter_messages()).is_some_and(
                |message| self::reload_transcript::turn_needs_continuation(session_id, message),
            ) {
                let Some(reminder) = headless_reload_continuation_message(
                    ReloadContext::peek_for_session(session_id).ok().flatten(),
                ) else {
                    recovery
                        .finish_unstarted_headless(session_id, "crashed", None)
                        .await;
                    continue;
                };
                let role = if headless {
                    reload_recovery::ReloadRecoveryRole::Headless
                } else {
                    reload_recovery::ReloadRecoveryRole::InterruptedPeer
                };
                let directive = crate::tool::selfdev::ReloadRecoveryDirective {
                    continuation_message: reminder,
                    reconnect_notice: Some("Resumed after reload".into()),
                };
                match reload_recovery::persist_intent(
                    &current_reload_id,
                    session_id,
                    role,
                    directive,
                    "migrated interrupted startup snapshot",
                ) {
                    Ok(()) => crate::logging::info(&format!(
                        "Scheduled recovery for {session_id}: running turn interrupted by reload"
                    )),
                    Err(error) => crate::logging::warn(&format!(
                        "Cannot migrate recovery intent for {session_id}: {error}"
                    )),
                }
            } else {
                let status = if owner_live { "ready" } else { "stopped" };
                recovery
                    .finish_unstarted_headless(session_id, status, None)
                    .await;
            }
        }
        recovery.reconcile_once().await
    }

    async fn recover_after_unattended_exit(
        &self,
        recovery: &recovery_owner::RecoveryOwner,
    ) -> recovery_owner::RecoveryPass {
        let (may_resume, reason, consume_stop) = match owner_stop::peek(&self.socket_path) {
            Ok(None) => (
                true,
                "daemon restarted without a reload handoff".to_owned(),
                false,
            ),
            Ok(Some(stop)) => (
                false,
                format!("owner stopped the daemon ({})", stop.reason),
                true,
            ),
            Err(error) => {
                // Cannot tell, so do not restart turns the owner may have ended.
                crate::logging::warn(&format!("Cannot read the owner stop record: {error:#}"));
                (false, "owner stop record unreadable".to_owned(), false)
            }
        };
        match owner_stop::cancel_pending(&self.socket_path, &reason, may_resume) {
            Ok(count) => {
                if count > 0 {
                    crate::logging::info(&format!(
                        "Cold start: cancelled {count} recovery intent(s) ({reason})"
                    ));
                }
                // A failed journal update must never lift the stop fence.
                if consume_stop && let Err(error) = owner_stop::clear(&self.socket_path) {
                    crate::logging::warn(&format!(
                        "Cannot retire the owner stop record: {error:#}"
                    ));
                }
            }
            Err(error) => {
                crate::logging::warn(&format!("Cannot cancel stale recovery intents: {error:#}"))
            }
        }
        for session_id in &self.running_before_restart {
            if reload_recovery::has_pending_for_session(session_id) {
                continue;
            }
            if crate::server::harness_listener::federation::spawn::is_hosted_seat_session(
                session_id,
            ) {
                recovery
                    .finish_unstarted_headless(session_id, "waiting", None)
                    .await;
                continue;
            }
            recovery
                .finish_unstarted_headless(
                    session_id,
                    "stopped",
                    Some("daemon stopped without a reload".into()),
                )
                .await;
        }
        recovery.reconcile_once().await
    }
}
