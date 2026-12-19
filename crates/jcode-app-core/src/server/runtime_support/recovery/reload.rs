use crate::server::reload_recovery::ReloadRecoveryRole;
use crate::server::{ReloadSignal, SwarmEvent, SwarmMember};
use crate::tool::selfdev::ReloadContext;
use jcode_agent_runtime::InterruptSignal;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{RwLock, broadcast, watch};

use super::SessionAgents;

pub(super) fn verify_exec_request(cmd: &str, git_hash: &str) -> anyhow::Result<Option<String>> {
    if matches!(cmd, "reload:verify-exec" | "reload:verify-boundary") {
        let binary = private_verify_exec_binary().ok_or_else(|| {
            anyhow::anyhow!("Exec verification requires a private verify-jcode daemon")
        })?;
        let mut target = jcode_build_support::runtime_generation::pin_path(&binary)?;
        target.git_hash = Some(git_hash.to_owned());
        let request_id = if cmd == "reload:verify-boundary" {
            super::reload_state::send_rollout_reload_signal(
                git_hash.to_owned(),
                target,
                None,
                crate::reload_state::rollout::RolloutReload {
                    id: crate::id::new_id("verify-rollout"),
                    deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(15),
                    force: false,
                    cancellation: None,
                },
            )?
        } else {
            super::reload_state::send_reload_signal_target(
                git_hash.to_owned(),
                None,
                false,
                target,
            )?
        };
        return Ok(Some(
            serde_json::json!({ "request_id": request_id }).to_string(),
        ));
    }
    Ok(None)
}

const RELOAD_GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) async fn verify_card_exec_gate(name: &str) {
    if private_verify_exec_binary().is_none() {
        return;
    }
    let Some(runtime) = jcode_env::var_os("JCODE_RUNTIME_DIR") else {
        return;
    };
    let control = std::path::PathBuf::from(runtime).join("control");
    if !control.join(format!("{name}.arm")).is_file() {
        return;
    }
    if let Err(error) = std::fs::write(control.join(format!("{name}.reached")), "") {
        crate::logging::warn(&format!("Cannot mark private reload gate {name}: {error}"));
        return;
    }
    if tokio::time::timeout(Duration::from_secs(12), async {
        while !control.join(format!("{name}.release")).is_file() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_err()
    {
        crate::logging::warn(&format!("Private reload gate {name} timed out"));
    }
}

/// How this server treats a reload marker written by another process.
///
/// `jcode.reload` is shared by sockets in one runtime directory. A custom socket can start
/// while the shared daemon is mid-reload, and both marker call sites below
/// treat a pid mismatch as "stale" and delete it, erasing that daemon's
/// in-flight `Starting` state and dropping the guard that makes clients wait
/// while it drains, so they would send work into a daemon about to interrupt
/// it.
///
/// Two production call sites consult this, and missing either leaves the hole
/// open:
///
/// - `clear_reload_marker_if_stale_for_pid` during bind;
/// - `publish_reload_socket_ready` once the accept loops are live, whose
///   `state.pid != current_pid` branch also clears.
///
/// Note what is *not* restricted: a custom-socket server still reloads itself
/// (`await_reload_signal` runs on every server), and on Unix the exec keeps
/// the same pid, so it must still advance its own marker to `SocketReady`.
/// Suppressing the publish outright left that marker stuck in `Starting` and
/// the server rejecting messages until it expired. The policy is therefore by
/// marker owner, not by socket.
pub(super) fn reload_marker_policy(
    socket_path: &std::path::Path,
) -> super::reload_state::ForeignMarkerPolicy {
    if super::socket::is_shared_socket(socket_path) {
        super::reload_state::ForeignMarkerPolicy::MayClear
    } else {
        super::reload_state::ForeignMarkerPolicy::Preserve
    }
}

/// Verification may exec only its staged binary, on its own socket and home.
pub(super) fn private_verify_exec_binary() -> Option<std::path::PathBuf> {
    #[cfg(not(unix))]
    return None;
    #[cfg(unix)]
    {
        for key in [
            "JCODE_TEST_SESSION",
            "JCODE_DEBUG_CONTROL",
            "JCODE_VERIFY_EXEC_RELOAD",
        ] {
            if jcode_env::var(key).as_deref() != Ok("1") {
                return None;
            }
        }
        let runtime = std::path::PathBuf::from(jcode_env::var_os("JCODE_RUNTIME_DIR")?)
            .canonicalize()
            .ok()?;
        let binary = std::env::current_exe().ok()?.canonicalize().ok()?;
        let home = crate::storage::jcode_dir().ok()?.canonicalize().ok()?;
        let socket = super::socket_path();
        if binary != runtime.join("jcode")
            || home != runtime.join("data")
            || socket.parent()?.canonicalize().ok()? != runtime
            || socket.file_name()? != "app.sock"
            || !runtime.join("owner").is_file()
        {
            return None;
        }
        Some(binary)
    }
}

pub(super) fn hosted_daemon() -> bool {
    jcode_env::var(crate::serverless_client::SERVERLESS_RUNTIME_ENV)
        .is_ok_and(|value| !value.trim().is_empty())
}

/// History and Reload each hold one request reservation. Background workers
/// can outlive their turns. This is a hint only: a peer can start work before
/// the listener reserves idle below.
pub(super) fn hosted_reload_busy() -> bool {
    hosted_daemon()
        && (!crate::turn_cancel_registry::active_session_ids().is_empty()
            || crate::runtime_activity::global().has_other_activity())
}

/// A hosted stream is a relay, not the owner of the turn. Interrupting it
/// drops the worker while the old gateway can still hold the session lease.
/// Don't queue a writer behind an active turn: nested tool calls and Stop
/// must still be admitted. Hold the idle reservation all the way to exec.
async fn wait_for_hosted_idle(
    gate: &crate::runtime_activity::ActivityGate,
) -> tokio::sync::OwnedRwLockWriteGuard<()> {
    loop {
        if let Some(idle) = gate.try_idle() {
            return idle;
        }
        // A release can race the notification subscription, and the last
        // reader can still hold its runtime lock when it notifies waiters.
        tokio::select! {
            () = gate.changed() => {},
            () = tokio::time::sleep(Duration::from_secs(1)) => {},
        }
    }
}

fn prepare_server_exec(cmd: &mut std::process::Command, socket_path: &std::path::Path) {
    // The replacement daemon must own the published socket paths. Unlink them
    // before exec so we never inherit a stale on-disk endpoint through reload.
    crate::server::cleanup_socket_pair(socket_path);
    cmd.env_remove("JCODE_READY_FD");

    // The shared daemon may have inherited stderr from the client process that
    // originally spawned it. Once that client exits, later reload execs can hit
    // SIGPIPE during boot when they emit provider/model notices to stderr,
    // killing the replacement server before it binds the socket. The daemon
    // logs to the file logger, so detach stdio for exec-based reloads.
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
}

/// Global flags the daemon was launched with that select its provider. The
/// replacement must serve the same provider (managed cloud hosts start with
/// `--provider jcode` when they have no model login of their own).
fn inherited_serve_flags(args: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut args = args.into_iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "serve" {
            break;
        }
        match arg.as_str() {
            "-p" | "--provider" | "-m" | "--model" => {
                if let Some(value) = args.next() {
                    out.push(arg);
                    out.push(value);
                }
            }
            _ if arg.starts_with("--provider=") || arg.starts_with("--model=") => out.push(arg),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod inherited_serve_flags_tests {
    use super::inherited_serve_flags;
    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }
    #[test]
    fn keeps_provider_and_model_before_serve_only() {
        assert_eq!(
            inherited_serve_flags(args(&[
                "jcode",
                "--provider",
                "jcode",
                "serve",
                "--socket",
                "/x"
            ])),
            args(&["--provider", "jcode"])
        );
        assert_eq!(
            inherited_serve_flags(args(&[
                "jcode",
                "--no-update",
                "--model=x",
                "serve",
                "--provider",
                "y"
            ])),
            args(&["--model=x"])
        );
        assert!(inherited_serve_flags(args(&["jcode", "serve"])).is_empty());
    }
}

async fn receive_reload_signal(
    rx: &mut watch::Receiver<Option<crate::server::ReloadSignal>>,
    last_request_id: &mut Option<String>,
) -> Option<crate::server::ReloadSignal> {
    // The reload watch channel keeps holding the last `Some(signal)` after it is
    // sent (it is never reset to `None`), so `borrow_and_update` would keep
    // handing back the same signal on every loop iteration. In production the
    // caller exec()s/exits after the first one, but a test-session listener just
    // `continue`s -- which previously turned into a hot busy-loop that starved
    // the runtime (single-threaded #[tokio::test]) and hung the reload e2e tests.
    // Dedupe by request_id so each distinct signal is delivered exactly once.
    loop {
        if let Some(signal) = rx.borrow_and_update().clone()
            && last_request_id.as_deref() != Some(signal.request_id.as_str())
        {
            *last_request_id = Some(signal.request_id.clone());
            return Some(signal);
        }

        if rx.changed().await.is_err() {
            return None;
        }
    }
}

pub(super) async fn await_reload_signal(
    sessions: crate::server::SessionAgents,
    swarm_state: super::SwarmState,
    shutdown_signals: Arc<RwLock<HashMap<String, InterruptSignal>>>,
    swarm_event_tx: broadcast::Sender<SwarmEvent>,
) {
    use std::process::Command as ProcessCommand;

    let swarm_members = &swarm_state.members;

    let mut rx = super::reload_state::reload_signal().1.clone();
    // Treat any signal already sitting in the (process-global) reload channel as
    // already handled: a server should only react to reload signals issued after
    // it started listening, never to a stale one left over from a previous run.
    // Without this, in-process servers sharing the global channel (e2e tests run
    // several in one process) each re-process the last reload signal on startup,
    // write a fresh `Starting` marker and reject every new message as reloading.
    // This must not be gated on `cfg!(test)`: integration tests link the library
    // without `cfg(test)`. A fresh production process starts with an empty
    // channel, so this is a no-op there.
    let mut last_request_id: Option<String> = rx
        .borrow_and_update()
        .as_ref()
        .map(|signal| signal.request_id.clone());

    #[cfg(unix)]
    tokio::spawn(crate::tool::restore_detached_task_monitoring());

    loop {
        let signal = match receive_reload_signal(&mut rx, &mut last_request_id).await {
            Some(signal) => signal,
            None => return,
        };

        crate::logging::info(&format!(
            "Server: reload signal received via channel request={} hash={} triggering_session={:?} prefer_selfdev_binary={}",
            signal.request_id, signal.hash, signal.triggering_session, signal.prefer_selfdev_binary
        ));
        super::reload_trace::record_value(
            &signal.request_id,
            "signal_received",
            serde_json::json!({
                "hash": signal.hash,
                "triggering_session": signal.triggering_session,
                "prefer_selfdev_binary": signal.prefer_selfdev_binary,
            }),
        );
        let hosted_idle = if signal.rollout.is_none() && hosted_daemon() {
            Some(wait_for_hosted_idle(crate::runtime_activity::global()).await)
        } else {
            None
        };
        let reload_started = std::time::Instant::now();
        if signal.rollout.is_none() {
            mark_reload_starting(&signal);
        }
        super::acknowledge_reload_signal(&signal);
        if hosted_idle.is_some() {
            super::client_session::notify_reloading(swarm_members).await;
        }

        let verify_exec = private_verify_exec_binary().is_some_and(|binary| {
            signal
                .target
                .as_ref()
                .is_some_and(|target| target.binary_path == binary)
        });
        if !verify_exec
            && jcode_env::var("JCODE_TEST_SESSION")
                .map(|value| {
                    let trimmed = value.trim();
                    !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
                })
                .unwrap_or(false)
        {
            crate::logging::info(
                "Server: JCODE_TEST_SESSION set, skipping process exec for reload test",
            );
            if signal.rollout.is_some() {
                reload_deferred(&signal, "exec disabled in this test session");
            }
            continue;
        }

        let Some(target) = signal.target.as_ref() else {
            super::write_reload_state(
                &signal.request_id,
                &signal.hash,
                super::ReloadPhase::Failed,
                Some("reload request has no immutable target".into()),
            );
            continue;
        };
        if let Err(error) = jcode_build_support::runtime_generation::validate_target(target) {
            super::write_reload_state(
                &signal.request_id,
                &signal.hash,
                super::ReloadPhase::Failed,
                Some(format!("{error:#}")),
            );
            continue;
        }

        // Ordinary tools may carry an external action or callback that cannot
        // be replayed safely. Leave admission open while existing opaque work
        // drains. Do not disturb detached commands.
        let activity = crate::turn_activity::global();
        let mut blocking_card_handoff = false;
        let boundary =
            if let Some(rollout) = signal.rollout.as_ref().filter(|rollout| !rollout.force) {
                let supports_boundary = rollout
                    .until(rollout.deadline, async {
                        Ok(super::boundary_handoff::target_capabilities(&target.binary_path).await)
                    })
                    .await;
                match supports_boundary {
                    Ok(capabilities) if capabilities.boundary_reload_v1 => {
                        blocking_card_handoff = capabilities.blocking_card_handoff_v1;
                        match activity.begin_boundary_drain(signal.triggering_session.as_deref()) {
                            Ok(drain) => Some(drain),
                            Err(error) => {
                                reload_deferred(&signal, error);
                                continue;
                            }
                        }
                    }
                    Ok(_) => None,
                    Err(error) => {
                        reload_deferred(&signal, error);
                        continue;
                    }
                }
            } else {
                None
            };
        let (window, _admission) = if let Some(rollout) = &signal.rollout {
            if boundary.is_some() {
                super::reload_trace::record_value(
                    &signal.request_id,
                    "boundary_drain_requested",
                    serde_json::json!({ "rollout_id": rollout.id }),
                );
            }
            let window = rollout
                .until(rollout.deadline, async {
                    verify_card_exec_gate("during-drain").await;
                    crate::background::global()
                        .drain_opaque_tasks_for_reload()
                        .await;
                    activity
                        .wait_for_rollout_window(
                            &rollout.id,
                            signal.triggering_session.as_deref(),
                            rollout.force,
                            rollout.cancellation.is_some(),
                            rollout.deadline,
                        )
                        .await
                })
                .await;
            match window {
                Ok(window) => (Some(window), None),
                Err(error) => {
                    reload_deferred(&signal, error);
                    continue;
                }
            }
        } else {
            crate::background::global()
                .drain_opaque_tasks_for_reload()
                .await;
            match activity.close_admission() {
                Ok(fence) => (None, Some(fence)),
                Err(error) => {
                    reload_deferred(&signal, error);
                    continue;
                }
            }
        };
        // A parked turn can own a separate paid cache ping. It is not a turn
        // blocker, so fence pings independently and retain the fence until exec.
        let _keepalive_fence = if signal.rollout.is_some() {
            let Some(fence) = crate::cache_keepalive::try_reload_fence() else {
                reload_deferred(
                    &signal,
                    "a paid cache keepalive is in flight; retry after it completes",
                );
                continue;
            };
            Some(fence)
        } else {
            None
        };
        let _transport_freeze = if signal.rollout.is_some() {
            let Some(freeze) = jcode_provider_openai_runtime::try_freeze_response_transports()
            else {
                reload_deferred(
                    &signal,
                    "a provider request or prewarm is active; retry after it completes or expires",
                );
                continue;
            };
            if jcode_provider_openai_runtime::live_response_socket_retry_after().is_some() {
                reload_deferred(
                    &signal,
                    "a provider transport became active during admission; retry after it expires",
                );
                continue;
            }
            Some(freeze)
        } else {
            None
        };
        let prepare = async {
            let mut snapshot = activity.snapshot();
            if signal
                .rollout
                .as_ref()
                .is_some_and(|rollout| !rollout.force)
            {
                let mut ask_calls = activity.checkpointable_ask_calls();
                ask_calls.retain(|(session, _)| {
                    Some(session.as_str()) != signal.triggering_session.as_deref()
                });
                crate::tool::interactive::checkpoint_cards(&ask_calls, blocking_card_handoff)?;
            }
            if boundary.is_some() {
                snapshot.sessions.retain(|session| {
                    session.phase != crate::turn_activity::TurnPhase::BoundaryParked
                });
            }
            persist_reload_recovery_intents_from_snapshot(
                &signal.request_id,
                swarm_members,
                signal.triggering_session.as_deref(),
                &snapshot,
                hosted_idle.is_none(),
            )
            .await;
            super::checkpoint_swarm_workers_for_restart(&swarm_state).await;
            super::reload_trace::record_value(
                &signal.request_id,
                "intent_persistence_complete",
                serde_json::json!({}),
            );

            let unfinished = if hosted_idle.is_some() {
                Vec::new()
            } else {
                graceful_shutdown_sessions(
                    &signal.request_id,
                    &sessions,
                    swarm_members,
                    &shutdown_signals,
                    &swarm_event_tx,
                    signal.triggering_session.as_deref(),
                )
                .await
            };
            if signal
                .rollout
                .as_ref()
                .is_some_and(|rollout| !rollout.force)
                && !unfinished.is_empty()
            {
                anyhow::bail!(
                    "durable checkpoint missing for {}",
                    unfinished
                        .into_iter()
                        .map(|session| match session.checkpoint_error {
                            Some(error) => format!("{} ({error})", session.session_id),
                            None => session.session_id,
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            persist_unpersisted_live_sessions(&signal.request_id, &sessions).await;
            crate::logging::info(&format!(
                "Server: graceful shutdown completed for reload request={} after {}ms state={}",
                signal.request_id,
                reload_started.elapsed().as_millis(),
                crate::server::reload_state_summary(std::time::Duration::from_secs(60))
            ));
            super::reload_trace::record_value(
                &signal.request_id,
                "graceful_shutdown_complete",
                serde_json::json!({
                    "elapsed_ms": reload_started.elapsed().as_millis(),
                    "state": crate::server::reload_state_summary(std::time::Duration::from_secs(60)),
                }),
            );

            // Replaying a partially executed tool could duplicate its side
            // effects. Let opaque, already-promoted futures finish here rather
            // than killing them or guessing whether they're safe to repeat.
            // Detached jobs are not part of this drain.
            crate::background::global()
                .drain_opaque_tasks_for_reload()
                .await;
            // Preparation can still be dropped by a rollout cancel or the hold
            // deadline, and the daemon keeps serving when it is. Drain without
            // ending write combining; the terminal flush runs at commit.
            super::lifecycle::drain_deferred_persistence().await;
            super::reload_trace::record_value(
                &signal.request_id,
                "opaque_background_tasks_drained",
                serde_json::json!({}),
            );
            Ok(())
        };
        let prepared = match (&signal.rollout, &window) {
            (Some(rollout), Some(window)) => rollout.until(window.deadline, prepare).await,
            _ => prepare.await,
        };
        if let Err(error) = prepared {
            drop(window);
            reload_deferred(&signal, error);
            continue;
        }

        let binary = &target.binary_path;
        let label = target.version_label.as_deref().unwrap_or("pinned-target");
        {
            if binary.exists() {
                let socket = super::socket_path();
                crate::logging::info(&format!(
                    "Server: exec'ing into {} binary {:?} (socket: {:?}, prep={}ms, state={})",
                    label,
                    binary,
                    socket,
                    reload_started.elapsed().as_millis(),
                    crate::server::reload_state_summary(std::time::Duration::from_secs(60))
                ));
                super::reload_trace::record_value(
                    &signal.request_id,
                    "exec_start",
                    serde_json::json!({
                        "binary_label": label,
                        "binary": binary,
                        "socket": socket,
                        "elapsed_ms": reload_started.elapsed().as_millis(),
                    }),
                );
                let mut cmd = ProcessCommand::new(binary);
                cmd.args(inherited_serve_flags(std::env::args()));
                if verify_exec {
                    cmd.args(["--no-update", "--no-selfdev", "--debug-socket"]);
                }
                super::lifecycle::append_reexec_serve_args(&mut cmd, &socket);
                // A daemon an embedder's seat once spawned carries that seat's
                // identity; its replacement must not keep it.
                jcode_env::remove_embedder_seat_env(&mut cmd);
                // Auto provider detection is dominated by credential-file probes.
                // The replacement process is the same trusted daemon with the same
                // environment, so carry the already-resolved, non-secret status
                // snapshot across exec instead of repeating those probes while the
                // socket is unavailable. Provider credentials themselves are still
                // loaded normally when their runtimes are constructed or used.
                if let Ok(auth_status) =
                    serde_json::to_string(&crate::auth::AuthStatus::check_fast())
                {
                    cmd.env("JCODE_RELOAD_AUTH_STATUS", auth_status);
                }
                if let Err(error) = jcode_build_support::runtime_generation::prepare_exec(
                    &mut cmd,
                    target,
                    &signal.request_id,
                ) {
                    if signal.rollout.is_some() {
                        reload_deferred(&signal, error);
                        continue;
                    }
                    super::write_reload_state(
                        &signal.request_id,
                        &signal.hash,
                        super::ReloadPhase::Failed,
                        Some(format!("{error:#}")),
                    );
                    crate::logging::error(&format!(
                        "Pinned reload target validation failed before exec: {error:#}"
                    ));
                    std::process::exit(42);
                }
                let handoff = if let Some(drain) = &boundary {
                    let members = swarm_members.read().await;
                    match super::boundary_handoff::stage(
                        &signal.request_id,
                        drain.parked_turns(),
                        &members,
                    ) {
                        Ok(handoff) => handoff,
                        Err(error) => {
                            reload_deferred(&signal, error);
                            continue;
                        }
                    }
                } else {
                    None
                };
                if window
                    .as_ref()
                    .is_some_and(|window| tokio::time::Instant::now() >= window.deadline)
                {
                    reload_deferred(&signal, "rollout admission deadline elapsed before exec");
                    continue;
                }
                if let Some(cancel) = signal
                    .rollout
                    .as_ref()
                    .and_then(|rollout| rollout.cancellation.as_ref())
                    && let Err(error) = cancel.commit()
                {
                    reload_deferred(&signal, error);
                    continue;
                }
                // No check below can abort this reload. End write combining so
                // updates submitted until the exec replaces this process cannot
                // wait on a timer that will never fire.
                super::lifecycle::flush_deferred_persistence().await;
                verify_card_exec_gate("after-save").await;
                let err = match crate::tool::interactive::exec_with_open_cards(
                    &signal.request_id,
                    blocking_card_handoff,
                    || {
                        // The drain can outlast every reader's max age. Age the
                        // marker from the exec so the replacement still reads it
                        // as a reload in flight.
                        mark_reload_starting(&signal);
                        prepare_server_exec(&mut cmd, &socket);
                        crate::platform::replace_process(&mut cmd)
                    },
                ) {
                    Ok(error) => error,
                    Err(error) => {
                        reload_deferred(
                            &signal,
                            format!("cannot stage open decision cards: {error:#}"),
                        );
                        continue;
                    }
                };
                drop(handoff);
                crate::server::write_reload_state(
                    &signal.request_id,
                    &signal.hash,
                    crate::server::ReloadPhase::Failed,
                    Some(err.to_string()),
                );
                crate::logging::error(&format!(
                    "Failed to exec into {} {:?}: {}",
                    label, binary, err
                ));
            } else if signal.rollout.is_some() {
                reload_deferred(&signal, format!("missing binary: {}", binary.display()));
                continue;
            } else {
                crate::server::write_reload_state(
                    &signal.request_id,
                    &signal.hash,
                    crate::server::ReloadPhase::Failed,
                    Some(format!("missing binary: {}", binary.display())),
                );
            }
        }
        std::process::exit(42);
    }
}

fn reload_deferred(signal: &ReloadSignal, error: impl std::fmt::Display) {
    let detail = format!("reload admission deferred: {error}");
    crate::logging::warn(&detail);
    super::write_reload_state(
        &signal.request_id,
        &signal.hash,
        super::ReloadPhase::Failed,
        Some(detail),
    );
}

fn mark_reload_starting(signal: &ReloadSignal) {
    super::write_reload_state(
        &signal.request_id,
        &signal.hash,
        super::ReloadPhase::Starting,
        signal.triggering_session.clone(),
    );
}

/// Swarm status can lag turn startup (or the member can be absent entirely).
pub(super) async fn persist_reload_recovery_intents(
    reload_id: &str,
    swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    triggering_session: Option<&str>,
) {
    persist_reload_recovery_intents_from_snapshot(
        reload_id,
        swarm_members,
        triggering_session,
        &crate::turn_activity::global().snapshot(),
        true,
    )
    .await;
}

/// A terminated daemon (SIGTERM from a stop, logout, or a killed parent) owes
/// its running turns the same durable recovery a reload gives them. The next
/// daemon admits these intents at startup without any client attaching.
pub(super) async fn persist_shutdown_recovery_intents(
    swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    socket: &std::path::Path,
) {
    let shutdown_id = super::owner_stop::shutdown_id(socket, std::process::id());
    persist_reload_recovery_intents(&shutdown_id, swarm_members, None).await;
}

async fn persist_reload_recovery_intents_from_snapshot(
    reload_id: &str,
    swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    triggering_session: Option<&str>,
    activity: &crate::turn_activity::ActivitySnapshot,
    interrupting: bool,
) {
    let candidates = {
        let members = swarm_members.read().await;
        let snapshot = members
            .iter()
            .map(|(session_id, member)| {
                serde_json::json!({
                    "session_id": session_id,
                    "status": member.status,
                    "is_headless": member.is_headless,
                    "swarm_id": member.swarm_id,
                    "role": member.role,
                })
            })
            .collect::<Vec<_>>();
        super::reload_trace::record_value(
            reload_id,
            "candidate_snapshot",
            serde_json::json!({
                "triggering_session": triggering_session,
                "members": snapshot,
                "activity": activity,
            }),
        );
        activity
            .recovery_sessions(triggering_session)
            .into_iter()
            .map(|id| {
                let headless = members.get(&id).is_some_and(|member| member.is_headless);
                (id, headless)
            })
            .collect::<Vec<_>>()
    };

    for (session_id, is_headless) in candidates {
        let reload_ctx = ReloadContext::peek_for_session(&session_id).ok().flatten();
        let is_triggering = Some(session_id.as_str()) == triggering_session;
        let Some(directive) = ReloadContext::recovery_directive_for_session(
            &session_id,
            reload_ctx.as_ref(),
            interrupting,
            None,
        ) else {
            super::reload_trace::record_value(
                reload_id,
                "intent_skipped",
                serde_json::json!({
                    "session_id": session_id,
                    "triggering": is_triggering,
                    "is_headless": is_headless,
                    "has_reload_ctx": reload_ctx.is_some(),
                    "reason": "no directive generated",
                }),
            );
            crate::logging::info(&format!(
                "reload recovery store: no directive generated for reload_id={} session={} triggering={} headless={} has_reload_ctx={}",
                reload_id,
                session_id,
                is_triggering,
                is_headless,
                reload_ctx.is_some()
            ));
            continue;
        };

        let role = if is_headless {
            ReloadRecoveryRole::Headless
        } else if is_triggering {
            ReloadRecoveryRole::Initiator
        } else {
            ReloadRecoveryRole::InterruptedPeer
        };
        let reason = if is_triggering {
            "triggering session for reload"
        } else if is_headless {
            "headless session running during reload"
        } else {
            "attached peer session running during reload"
        };

        if let Err(err) =
            super::reload_recovery::persist_intent(reload_id, &session_id, role, directive, reason)
        {
            super::reload_trace::record_value(
                reload_id,
                "intent_persist_failed",
                serde_json::json!({
                    "session_id": session_id,
                    "error": err.to_string(),
                }),
            );
            crate::logging::warn(&format!(
                "reload recovery store: failed to persist intent reload_id={} session={}: {}",
                reload_id, session_id, err
            ));
        } else {
            crate::logging::info(&format!(
                "Scheduled recovery for {session_id}: running turn interrupted by reload"
            ));
            super::reload_trace::record_value(
                reload_id,
                "intent_persisted",
                serde_json::json!({
                    "session_id": session_id,
                    "triggering": is_triggering,
                    "is_headless": is_headless,
                }),
            );
        }
    }
}

/// Snapshot live in-memory sessions that have no durable file in `sessions/`
/// yet (for example newly opened empty panels in Desktop/iOS/SDK/TUI) into the
/// transient reload-handoff store so reconnecting clients do not hit
/// `Unknown session` after the daemon execs into its replacement binary.
pub(super) async fn persist_unpersisted_live_sessions(
    reload_id: &str,
    sessions: &SessionAgents,
) -> usize {
    let pruned = crate::session::prune_expired_reload_handoffs();
    let live = sessions.snapshot().await;

    let mut snapshots = Vec::new();
    let mut skipped_busy = 0usize;
    for (session_id, agent_arc) in live {
        if crate::session::session_exists(&session_id) {
            continue;
        }
        match tokio::time::timeout(Duration::from_millis(50), agent_arc.lock()).await {
            Ok(agent) => {
                if !crate::session::session_exists(&session_id) {
                    snapshots.push(crate::agent::Agent::read_session(&agent, Clone::clone));
                }
            }
            Err(_) => {
                skipped_busy += 1;
            }
        }
    }

    let mut saved = 0usize;
    let mut failed = 0usize;
    for snapshot in snapshots {
        match crate::session::save_reload_handoff(&snapshot) {
            Ok(()) => saved += 1,
            Err(error) => {
                failed += 1;
                crate::logging::warn(&format!(
                    "Server: failed to persist reload handoff for unpersisted live session {}: {}",
                    snapshot.id(),
                    error
                ));
            }
        }
    }

    if saved > 0 || failed > 0 || pruned > 0 || skipped_busy > 0 {
        crate::logging::info(&format!(
            "Server: reload live-session handoff complete request={} saved={} failed={} skipped_busy={} pruned={}",
            reload_id, saved, failed, skipped_busy, pruned
        ));
        super::reload_trace::record_value(
            reload_id,
            "live_session_handoffs_persisted",
            serde_json::json!({
                "saved": saved,
                "failed": failed,
                "skipped_busy": skipped_busy,
                "pruned": pruned,
            }),
        );
    }

    saved
}

pub(super) fn signal_session_for_reload(session_id: &str, signal: &InterruptSignal) {
    crate::turn_cancel_registry::mark_interruption(
        session_id,
        crate::turn_cancel_registry::TurnInterruptionReason::Reload,
    );
    signal.fire();
}

pub(super) async fn graceful_shutdown_sessions(
    reload_id: &str,
    _sessions: &SessionAgents,
    swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    shutdown_signals: &Arc<RwLock<HashMap<String, InterruptSignal>>>,
    swarm_event_tx: &broadcast::Sender<SwarmEvent>,
    triggering_session: Option<&str>,
) -> Vec<crate::turn_activity::SessionActivity> {
    graceful_shutdown_sessions_with_timeout(
        reload_id,
        _sessions,
        swarm_members,
        shutdown_signals,
        swarm_event_tx,
        RELOAD_GRACEFUL_SHUTDOWN_TIMEOUT,
        triggering_session,
    )
    .await
}

async fn graceful_shutdown_sessions_with_timeout(
    reload_id: &str,
    _sessions: &SessionAgents,
    _swarm_members: &Arc<RwLock<HashMap<String, SwarmMember>>>,
    shutdown_signals: &Arc<RwLock<HashMap<String, InterruptSignal>>>,
    _swarm_event_tx: &broadcast::Sender<SwarmEvent>,
    timeout: Duration,
    triggering_session: Option<&str>,
) -> Vec<crate::turn_activity::SessionActivity> {
    checkpoint_active_sessions(
        reload_id,
        crate::turn_activity::global(),
        shutdown_signals,
        timeout,
        triggering_session,
    )
    .await
}

async fn checkpoint_active_sessions(
    reload_id: &str,
    activity: &crate::turn_activity::ActivityRegistry,
    shutdown_signals: &Arc<RwLock<HashMap<String, InterruptSignal>>>,
    timeout: Duration,
    triggering_session: Option<&str>,
) -> Vec<crate::turn_activity::SessionActivity> {
    let active: Vec<_> = activity
        .snapshot()
        .sessions
        .into_iter()
        .filter(|session| {
            session.is_busy() && session.phase != crate::turn_activity::TurnPhase::BoundaryParked
        })
        .map(|session| session.session_id)
        .collect();
    let mut unsignalable = Vec::new();
    {
        let signals = shutdown_signals.read().await;
        for session_id in &active {
            activity.checkpoint_requested(session_id);
            // Registered execution signals are authoritative even when the
            // connection has gone away or never published a sender.
            let mut senders = crate::turn_cancel_registry::active_turn_signals(session_id);
            if let Some(signal) = signals.get(session_id) {
                senders.push(signal.clone());
            }
            if senders.is_empty() {
                unsignalable.push(session_id.clone());
            }
            for signal in senders {
                signal_session_for_reload(session_id, &signal);
            }
            super::reload_trace::record_value(
                reload_id,
                "shutdown_signal_sent",
                serde_json::json!({
                    "session_id": session_id,
                    "triggering_session": triggering_session,
                    "signal_available": !unsignalable.contains(session_id),
                }),
            );
        }
    }
    if !unsignalable.is_empty() {
        super::reload_trace::record_value(
            reload_id,
            "shutdown_unsignalable_sessions",
            serde_json::json!({ "sessions": unsignalable }),
        );
        crate::logging::warn(&format!(
            "Server: checkpoint participants have no shutdown signal: {unsignalable:?}"
        ));
    }
    let watched: Vec<_> = active
        .into_iter()
        .filter(|id| Some(id.as_str()) != triggering_session)
        .collect();
    let unfinished = activity.wait_for_checkpoints(&watched, timeout).await;
    super::reload_trace::record_value(
        reload_id,
        "checkpoint_wait_complete",
        serde_json::json!({
            "initiator_excluded": triggering_session,
            "unfinished": unfinished,
            "timeout_ms": timeout.as_millis(),
        }),
    );
    if unfinished.is_empty() {
        crate::logging::info("Server: all watched sessions acknowledged durable checkpoints");
    } else {
        crate::logging::warn(&format!(
            "Server: reload checkpoint timeout after {}ms, unfinished: {unfinished:?}",
            timeout.as_millis()
        ));
    }
    unfinished
}

#[cfg(test)]
#[path = "reload_tests.rs"]
mod reload_tests;
