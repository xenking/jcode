#![cfg_attr(test, allow(clippy::await_holding_lock))]

use anyhow::Result;
use serde::Serialize;
use std::io::{Read, Write};
use std::net::ToSocketAddrs;

use crate::{browser, gateway, memory, session, storage};

mod ambient;
mod cloud_sessions;
mod menubar;
mod provider_setup;
mod report_info;
mod restart;
mod run_interrupt;
mod run_prompt;
mod titles;

pub(crate) use super::auth_test::run_post_login_validation;
#[cfg(test)]
pub(crate) use super::auth_test::{
    AuthTestChoicePlan, AuthTestTarget, ResolvedAuthTestTarget, auth_test_choice_plan,
    auth_test_error_is_retryable, configured_auth_test_targets, resolve_auth_test_targets,
};
pub use super::auth_test::{
    run_auth_test_command, run_auth_test_context_audit_command, run_auth_test_coverage_command,
};
pub use menubar::{ensure_menubar_helper_running, run_menubar_command};
pub(crate) use provider_setup::{ProviderAddOptions, run_provider_add_command};
pub use restart::{
    maybe_run_pending_restart_restore_on_startup, run_restart_clear_command,
    run_restart_restore_command, run_restart_save_command, run_restart_status_command,
};
pub(crate) use titles::run_titles_command;

pub use ambient::{AmbientSubcommand, run_ambient_command};
pub use cloud_sessions::{CloudSessionsSubcommand, CloudSubcommand, run_cloud_command};
pub use run_prompt::RunPrompt;

pub async fn run_transcript_command(
    text: Option<String>,
    mode: crate::protocol::TranscriptMode,
    session: Option<String>,
) -> Result<()> {
    let text = if let Some(text) = text {
        text
    } else {
        let mut stdin = String::new();
        std::io::stdin().read_to_string(&mut stdin)?;
        let trimmed = stdin.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            anyhow::bail!("Provide transcript text as an argument or pipe it via stdin")
        }
        trimmed.to_string()
    };

    // Focused-window lookup needs the user's compositor, so it happens here in
    // the client rather than in the (possibly remote) server.
    let session = session.or_else(|| {
        jcode_voice::dictation::focused_jcode_session()
            .ok()
            .flatten()
    });
    let mut client = crate::server::Client::connect_debug().await?;
    let request_id = client.send_transcript(&text, mode, session).await?;

    loop {
        match unwrap_turn_event(client.read_event().await?) {
            crate::protocol::ServerEvent::Ack { id } if id == request_id => {}
            crate::protocol::ServerEvent::Done { id } if id == request_id => return Ok(()),
            crate::protocol::ServerEvent::Error { id, message, .. } if id == request_id => {
                anyhow::bail!(message)
            }
            _ => {}
        }
    }
}

/// `jcode companion --no-*` flags. Each turns a feature off on top of the
/// `[companion]` config. A flag can never turn on something config disables.
#[derive(Debug, Default, Clone, Copy)]
pub struct CompanionFlags {
    pub no_voice: bool,
    pub no_voice_waveform: bool,
    pub no_voice_notifications: bool,
    pub no_jarvis_fn_key: bool,
    pub no_jarvis_fn_launch: bool,
    pub no_open: bool,
    pub no_spawn_terminal: bool,
    pub no_lid: bool,
    pub no_browser_updates: bool,
}

impl CompanionFlags {
    pub fn apply(self, options: &mut jcode_companion::CompanionOptions) {
        options.voice &= !self.no_voice;
        options.voice_waveform &= !self.no_voice_waveform;
        options.voice_notifications &= !self.no_voice_notifications;
        options.jarvis_fn_key &= !self.no_jarvis_fn_key;
        options.jarvis_fn_launch &= !self.no_jarvis_fn_launch;
        options.open &= !self.no_open;
        options.spawn_terminal &= !self.no_spawn_terminal;
        options.lid &= !self.no_lid;
        options.browser_updates &= !self.no_browser_updates;
    }
}

pub async fn run_companion_command(status: bool, flags: CompanionFlags) -> Result<()> {
    use crate::companion_client::{CompanionRequest, request_async};
    if status {
        match request_async(CompanionRequest::Status, std::time::Duration::from_secs(2)).await {
            Ok(response) => {
                println!(
                    "{} at {} (capabilities: {})",
                    response.message,
                    crate::companion_client::socket_path().display(),
                    response.capabilities.join(", ")
                );
                return Ok(());
            }
            Err(error) => anyhow::bail!("{error}"),
        }
    }
    let mut options = jcode_companion::CompanionOptions::from_config();
    flags.apply(&mut options);
    jcode_companion::run(options).await
}

pub async fn run_dictate_command(type_output: bool) -> Result<()> {
    let run = jcode_voice::dictation::run_configured().await?;

    if type_output {
        jcode_voice::dictation::type_text(&run.text)
    } else {
        run_transcript_command(Some(run.text), run.mode, None).await
    }
}

#[derive(Serialize)]
struct SessionRenameOutput {
    session_id: String,
    display_name: String,
    title: Option<String>,
    cleared: bool,
}

pub fn run_session_rename_command(
    session_ref: &str,
    name: Option<&str>,
    clear: bool,
    json: bool,
) -> Result<()> {
    let resolved_id = session::find_session_by_name_or_id(session_ref)?;
    let mut session = session::Session::load(&resolved_id)?;

    if clear {
        session.rename_title(None);
    } else {
        let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) else {
            anyhow::bail!("Provide a session name or use --clear");
        };
        session.rename_title(Some(name.to_string()));
    }

    session.save()?;
    crate::tui::session_picker::invalidate_session_list_cache();

    let output = SessionRenameOutput {
        session_id: session.id().to_owned(),
        display_name: session.display_name().to_string(),
        title: session.display_title().map(ToOwned::to_owned),
        cleared: clear,
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else if clear {
        println!(
            "Cleared custom name for session {} ({}).",
            output.display_name, output.session_id
        );
    } else if let Some(title) = output.title.as_deref() {
        println!(
            "Renamed session {} ({}) to \"{}\".",
            output.display_name, output.session_id, title
        );
    }

    Ok(())
}

pub enum MemorySubcommand {
    List {
        scope: String,
        tag: Option<String>,
    },
    Search {
        query: String,
        semantic: bool,
    },
    Export {
        output: String,
        scope: String,
    },
    Import {
        input: String,
        scope: String,
        overwrite: bool,
    },
    Stats,
    ClearTest,
}

mod memory_commands;
pub use memory_commands::run_memory_command;
#[cfg(test)]
use memory_commands::run_memory_command_for_dir;

pub fn run_pair_command(list: bool, revoke: Option<String>, harness: bool) -> Result<()> {
    let _lock = gateway::DeviceRegistry::lock_for_update()?;
    let mut registry = gateway::DeviceRegistry::load();

    if list {
        if registry.devices.is_empty() {
            eprintln!("No paired devices.");
        } else {
            eprintln!("\x1b[1mPaired devices:\x1b[0m\n");
            for device in &registry.devices {
                let last_seen = &device.last_seen;
                eprintln!("  \x1b[36m{}\x1b[0m  ({})", device.name, device.id);
                eprintln!("    Paired: {}  Last seen: {}", device.paired_at, last_seen);
                if let Some(ref apns) = device.apns_token {
                    eprintln!("    APNs: {}...", &apns[..apns.len().min(16)]);
                }
                eprintln!();
            }
        }
        return Ok(());
    }

    if let Some(ref target) = revoke {
        let before = registry.devices.len();
        registry
            .devices
            .retain(|d| d.id != *target && d.name != *target);
        if registry.devices.len() < before {
            registry.save()?;
            eprintln!("\x1b[32m✓\x1b[0m Revoked device: {}", target);
        } else {
            eprintln!("\x1b[31m✗\x1b[0m No device found matching: {}", target);
        }
        return Ok(());
    }

    let gw_config = &crate::config::config().gateway;

    if harness {
        let is_loopback = gw_config
            .bind_addr
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback());
        if !gw_config.enabled || !gw_config.harness_enabled || !is_loopback {
            anyhow::bail!(
                "Harness pairing requires [gateway] enabled = true, harness_enabled = true, and a loopback bind_addr"
            );
        }
        let code = registry.generate_pairing_code_scoped(gateway::DeviceScope::Harness);
        registry.save()?;
        eprintln!("Desktop pairing code: {code} (expires in 5 minutes)");
        return Ok(());
    }

    if !gw_config.enabled {
        eprintln!("\x1b[33m⚠\x1b[0m  Gateway is disabled. Enable it in ~/.jcode/config.toml:\n");
        eprintln!("    \x1b[2m[gateway]\x1b[0m");
        eprintln!("    \x1b[2menabled = true\x1b[0m");
        eprintln!("    \x1b[2mport = {}\x1b[0m\n", gw_config.port);
        eprintln!("  Then restart the jcode server.\n");
    }

    let code = registry.generate_pairing_code();
    let connect_host = resolve_connect_host(&gw_config.bind_addr);
    let pair_uri = format!(
        "jcode://pair?host={}&port={}&code={}",
        connect_host, gw_config.port, code
    );

    eprintln!();
    eprintln!("  \x1b[1mScan with the jcode iOS app:\x1b[0m\n");
    match jcode_terminal_prompt::qr::render_unicode_qr(&pair_uri) {
        Ok(qr) => {
            for line in qr.lines() {
                eprintln!("  {line}");
            }
        }
        Err(_) => eprintln!("  \x1b[33m(QR code generation failed)\x1b[0m"),
    }
    eprintln!();
    eprintln!(
        "  Pairing code:  \x1b[1;37m{} {}\x1b[0m   \x1b[2m(expires in 5 minutes)\x1b[0m",
        &code[..3],
        &code[3..]
    );
    let resolved_hint = format!("{}:{}", connect_host, gw_config.port);
    let bind_hint = format!("{}:{}", gw_config.bind_addr, gw_config.port);
    eprintln!("  Connect host:  \x1b[36m{}\x1b[0m", resolved_hint);
    if connect_host != gw_config.bind_addr {
        eprintln!("  Bind address:  \x1b[2m{}\x1b[0m", bind_hint);
    }

    if connect_host == gateway::UNKNOWN_CONNECT_HOST {
        eprintln!(
            "\n  \x1b[33mTip:\x1b[0m set JCODE_GATEWAY_HOST to your reachable Tailscale hostname."
        );
    }

    if (gw_config.bind_addr.as_str(), gw_config.port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut it| it.next())
        .is_none()
    {
        eprintln!(
            "  \x1b[33mWarning:\x1b[0m gateway bind address appears invalid: {}",
            bind_hint
        );
    }
    eprintln!();

    Ok(())
}

pub use gateway::{detect_tailscale_dns_name, parse_tailscale_dns_name, resolve_connect_host};

pub async fn run_browser(action: &str, requested: Option<&str>) -> Result<()> {
    match action {
        "setup" => browser::run_setup_command_for(requested).await?,
        "detect" => {
            let target = browser::resolve_target_browser(requested)?;
            println!("Browser detection");
            println!(
                "  target: {} ({})",
                target.kind.display_name(),
                target.source.describe()
            );
            match crate::browser_detect::system_default_browser_id() {
                Some(id) => println!("  system default: {}", id),
                None => println!("  system default: unknown"),
            }
            let installed: Vec<&str> = crate::browser_detect::ALL_BROWSERS
                .iter()
                .filter(|k| k.is_installed())
                .map(|k| k.id())
                .collect();
            println!(
                "  installed: {}",
                if installed.is_empty() {
                    "none detected".to_string()
                } else {
                    installed.join(", ")
                }
            );
            if let Some(saved) = browser::saved_browser_preference() {
                println!("  configured by setup: {}", saved.id());
            }
            println!("\nOverride with `jcode browser setup <browser>` or JCODE_BROWSER=<browser>.");
        }
        "status" => {
            let target = browser::resolve_target_browser(requested)?;
            let name = target.kind.display_name();
            let status = browser::ensure_browser_ready_noninteractive_for(&target).await?;
            println!("Browser automation");
            println!("  backend: {}", status.backend);
            println!("  browser: {} ({})", status.browser, status.detected_via);
            if let Some(connected) = &status.connected_browser {
                println!("  connected browser: {}", connected);
            }
            println!(
                "  binary: {}",
                if status.binary_installed {
                    "installed"
                } else {
                    "missing"
                }
            );
            println!(
                "  setup: {}",
                if status.setup_complete {
                    "complete"
                } else {
                    "not complete"
                }
            );
            println!(
                "  bridge: {}",
                if status.responding {
                    "responding"
                } else {
                    "not responding"
                }
            );
            println!(
                "  compatibility: {}",
                if status.compatible {
                    "ok"
                } else if !status.responding {
                    "unknown (bridge not responding)"
                } else {
                    "extension/bridge mismatch"
                }
            );
            if !status.missing_actions.is_empty() {
                println!("  missing actions: {}", status.missing_actions.join(", "));
            }

            if status.ready && !browser::status_answered_by(&status, target.kind) {
                let answering = status
                    .connected_browser
                    .as_deref()
                    .unwrap_or("another browser");
                println!(
                    "\n{name} is not connected: the bridge that answered belongs to {answering}. Browser actions with browser={} will fail until {name} runs the Browser Agent Bridge extension. Run `jcode browser setup {}` to set it up.",
                    target.kind.id(),
                    target.kind.id()
                );
                if browser::is_browser_running(target.kind)
                    && let Some(diagnosis) = browser::diagnose_silent_chromium_bridge(target.kind)
                {
                    println!("{diagnosis}");
                }
            } else if status.ready {
                println!("\nBuilt-in browser tool is ready.");
            } else if status.responding && !status.compatible {
                println!(
                    "\nThe browser bridge is connected, but the installed extension is out of date for this jcode build. Run `jcode browser setup` to repair or update it."
                );
            } else if status.binary_installed && !browser::is_browser_running(target.kind) {
                println!(
                    "\n{} is not running, so the bridge cannot respond. Start {} (or run a browser tool action, which launches it automatically), then re-check status. Setup is one-time and does not need to be re-run.",
                    name, name
                );
            } else if status.binary_installed {
                println!(
                    "\n{} is running, but the bridge is not responding. Check that the Browser Agent Bridge extension is enabled ({}). Run `jcode browser setup` only to repair the install.",
                    name,
                    target.kind.extensions_page()
                );
                if let Some(diagnosis) = browser::diagnose_silent_chromium_bridge(target.kind) {
                    println!("{diagnosis}");
                }
            } else {
                println!("\nRun `jcode browser setup` to install or repair it.");
            }
        }
        other => {
            eprintln!("Unknown browser action: {}", other);
            eprintln!("Available: setup [browser], status [browser], detect");
            std::process::exit(1);
        }
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct RunCommandReport {
    session_id: String,
    provider: String,
    model: String,
    text: String,
    usage: crate::agent::TokenUsage,
    run_usage: Option<RunUsage>,
}

#[derive(Debug, Default)]
struct NdjsonRunState {
    text: String,
    session_id: Option<String>,
    upstream_provider: Option<String>,
    connection_type: Option<String>,
    connection_phase: Option<String>,
    status_detail: Option<String>,
    requested_service_tier: Option<String>,
    served_service_tier: Option<String>,
}

impl NdjsonRunState {
    /// Compare wire metadata only. A match is not independent confirmation of
    /// backend routing or billing, especially on subscription-backed endpoints.
    fn service_tier_report_status(&self) -> &'static str {
        let Some(reported) = self.served_service_tier.as_deref() else {
            return "not_reported";
        };
        if reported == "auto" {
            return "unresolved";
        }
        fn canonical(tier: &str) -> &str {
            match tier {
                "off" | "standard" | "default" | "auto" => "default",
                "fast" | "priority" => "priority",
                _ => tier,
            }
        }
        if canonical(self.requested_service_tier.as_deref().unwrap_or("default"))
            == canonical(reported)
        {
            "reported_match"
        } else {
            "reported_mismatch"
        }
    }
}

pub fn run_auth_status_command(emit_json: bool) -> Result<()> {
    report_info::run_auth_status_command(emit_json)
}

pub async fn run_auth_doctor_command(
    provider_arg: Option<&str>,
    validate: bool,
    emit_json: bool,
) -> Result<()> {
    report_info::run_auth_doctor_command(provider_arg, validate, emit_json).await
}

pub fn run_provider_list_command(emit_json: bool) -> Result<()> {
    report_info::run_provider_list_command(emit_json)
}

pub async fn run_provider_current_command(
    choice: &super::provider_init::ProviderChoice,
    model: Option<&str>,
    emit_json: bool,
) -> Result<()> {
    report_info::run_provider_current_command(choice, model, emit_json).await
}

pub fn run_version_command(emit_json: bool) -> Result<()> {
    report_info::run_version_command(emit_json)
}

pub async fn run_usage_command(
    emit_json: bool,
    requests: bool,
    dump_redacted: Option<std::path::PathBuf>,
) -> Result<()> {
    if let Some(path) = dump_redacted {
        return report_info::run_usage_dump(&path).await;
    }
    if requests {
        return report_info::run_request_usage_command(emit_json);
    }
    report_info::run_usage_command(emit_json).await
}

/// Explicitly pin the daemon's shared-server channel to an installed build.
/// Promotion and reload intentionally remain separate operations: updates may
/// advance a shared server that tracks stable, but must not overwrite a build
/// the user deliberately promoted here.
pub fn run_server_promote_command(version: Option<&str>, emit_json: bool) -> Result<()> {
    #[derive(Serialize)]
    struct ServerPromoteReport {
        version: String,
        previous: Option<String>,
        binary: String,
        promoted: bool,
        detail: String,
    }

    let version = match version {
        Some(version) => version.to_string(),
        None => crate::build::read_current_version()?.ok_or_else(|| {
            anyhow::anyhow!("No current version is installed; pass an installed VERSION explicitly")
        })?,
    };
    let previous = crate::build::promote_version_to_shared_server(&version)?;
    let binary = crate::build::version_binary_path(&version)?;
    let promoted = previous.as_deref() != Some(version.as_str());
    let detail = if promoted {
        format!(
            "shared-server channel {} -> {}. Run `jcode server reload` to apply it to the running daemon.",
            previous.as_deref().unwrap_or("<unset>"),
            version
        )
    } else {
        format!(
            "shared-server channel already points to {}. Run `jcode server reload` if the running daemon has not applied it.",
            version
        )
    };
    let report = ServerPromoteReport {
        version,
        previous,
        binary: binary.display().to_string(),
        promoted,
        detail,
    };

    if emit_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{}", report.detail);
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct ServerReloadReport {
    socket: String,
    had_listener: bool,
    forced: bool,
    reloaded: bool,
    already_current: bool,
    handoff_ready: bool,
    detail: String,
}

fn validate_server_reload_report(report: &ServerReloadReport) -> Result<()> {
    // A reload that asked the old server to hand over, and then never saw the
    // new one take the socket, did not succeed. It is the one outcome a caller
    // cannot infer from the exit status alone: until now every path here
    // returned Ok(()), and the distinction lived only inside the JSON body.
    //
    // Scope is deliberately narrow, because the comment below documents that
    // an installer may call `jcode server reload` unconditionally. The two
    // states that are arguably a success keep exit 0: there was nothing
    // running (`had_listener == false`), or the binary was already current
    // (`already_current`). Only the not-ready handoff, where the daemon is
    // genuinely not serving yet, reports failure.
    // A queued hosted reload has not begun handoff. Its old daemon remains
    // usable and the report must not claim a new binary is already serving.
    if report.reloaded && !report.handoff_ready {
        anyhow::bail!(
            "jcode server reload was requested but the new server never became ready: {}",
            report.detail
        );
    }
    Ok(())
}

/// Gracefully reload the running background server onto the newest binary.
///
/// This is the preferred upgrade path (issue #291): instead of killing the
/// daemon and dropping live headless/swarm sessions, we ask it to hand its
/// sessions off to a freshly exec'd server (the same path `/reload` uses).
///
/// Behavior:
/// - With `force == false` (the default), the server only reloads when it is
///   provably running older code than an available reload candidate. A server
///   already on the newest binary reports "already up to date" and does
///   nothing, which keeps an installer from downgrading a newer/dev daemon or
///   re-entering the reload-loop family (#277).
/// - `force` bypasses the version check. A serverless daemon still waits
///   for active work to finish before dropping its gateway connections.
/// - If no server is running, this is a successful no-op so installers can call
///   it unconditionally.
pub async fn run_server_reload_command(force: bool, emit_json: bool) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    run_server_reload_command_to(force, emit_json, &mut stdout).await
}

async fn run_server_reload_command_to(
    force: bool,
    emit_json: bool,
    stdout: &mut impl Write,
) -> Result<()> {
    use crate::protocol::ServerEvent;
    use std::time::Duration;

    let socket = crate::server::socket_path();

    let mut emit = |report: ServerReloadReport| -> Result<()> {
        let outcome = validate_server_reload_report(&report);
        if emit_json {
            serde_json::to_writer_pretty(&mut *stdout, &report)?;
            stdout.write_all(b"\n")?;
        } else if !report.detail.is_empty() {
            writeln!(stdout, "{}", report.detail)?;
        }
        outcome
    };

    // No server? Nothing to reload. This is a success so an installer can call
    // `jcode server reload` unconditionally after swapping the binary.
    if !crate::server::has_live_listener(&socket).await {
        let reaped = crate::server::reap_stale_socket_if_dead(&socket).await;
        let detail = if reaped {
            "No running jcode server found; cleared a stale socket.".to_string()
        } else {
            "No running jcode server found; nothing to reload.".to_string()
        };
        return emit(ServerReloadReport {
            socket: socket.display().to_string(),
            had_listener: false,
            forced: force,
            reloaded: false,
            already_current: false,
            handoff_ready: false,
            detail,
        });
    }

    let mut client = crate::server::Client::connect().await?;

    // The server requires `Subscribe` as the first frame and rejects any other
    // opening request with "Client must Subscribe with a working_dir before
    // sending stateful requests", so `reload` alone always failed (issue #648).
    // `subscribe()` defaults `working_dir` to the current directory.
    client.subscribe().await?;

    // Before asking the (possibly older) daemon to reload, repair a stale
    // `shared-server` channel from the client side. The running server resolves
    // its reload target from that channel; if it still points at the server's
    // own old binary (the "current client, stale server" state, e.g. after a
    // no-op `/update`), a forced reload would just re-exec the same old binary.
    // Repointing shared-server -> stable when stable is strictly newer gives the
    // reload a newer binary to exec into. Never downgrades; preserves a fresher
    // self-dev pin. Best-effort: a failure here must not block the reload.
    match crate::build::repair_stale_shared_server_channel() {
        Ok(crate::build::SharedServerRepair::Repaired {
            repaired_to,
            previous,
        }) => {
            crate::logging::info(&format!(
                "server reload: repaired stale shared-server channel {:?} -> {} before reload",
                previous, repaired_to
            ));
        }
        Ok(crate::build::SharedServerRepair::AlreadyCurrent) => {}
        Err(err) => {
            crate::logging::warn(&format!(
                "server reload: shared-server channel repair failed (continuing): {}",
                err
            ));
        }
    }

    let request_id = client.reload_with_force(force).await?;

    let mut reloading = false;
    let mut skipped = false;

    loop {
        match client.read_event().await.map(unwrap_turn_event) {
            Ok(ServerEvent::Ack { id }) if id == request_id => {}
            Ok(ServerEvent::Reloading { .. }) => {
                reloading = true;
            }
            Ok(ServerEvent::ReloadProgress { step, .. }) if step == "skip" => {
                skipped = true;
            }
            Ok(ServerEvent::ReloadProgress { step, message, .. }) if step == "deferred" => {
                return emit(ServerReloadReport {
                    socket: socket.display().to_string(),
                    had_listener: true,
                    forced: force,
                    reloaded: false,
                    already_current: false,
                    handoff_ready: false,
                    detail: message,
                });
            }
            Ok(ServerEvent::ReloadProgress { .. }) => {}
            Ok(ServerEvent::Done { id }) if id == request_id => break,
            Ok(ServerEvent::Error { id, message, .. }) if id == request_id => {
                anyhow::bail!("server reload failed: {message}");
            }
            Ok(_) => {}
            Err(e) => {
                if reloading {
                    break;
                }
                return Err(e);
            }
        }
    }

    if skipped && !reloading {
        return emit(ServerReloadReport {
            socket: socket.display().to_string(),
            had_listener: true,
            forced: force,
            reloaded: false,
            already_current: true,
            handoff_ready: true,
            detail: "jcode server is already running the newest binary; no reload needed."
                .to_string(),
        });
    }

    let handoff_ready = matches!(
        crate::server::await_reload_handoff(&socket, Duration::from_secs(30)).await,
        crate::server::ReloadWaitStatus::Ready
    );

    let detail = if handoff_ready {
        "jcode server reloaded onto the newest binary.".to_string()
    } else {
        "jcode server reload requested; the new server is still coming up.".to_string()
    };

    emit(ServerReloadReport {
        socket: socket.display().to_string(),
        had_listener: true,
        forced: force,
        reloaded: true,
        already_current: false,
        handoff_ready,
        detail,
    })
}

/// Stop the running background server gracefully and clear its socket.
///
/// Intended for use after an upgrade so the next launch starts the freshly
/// installed binary instead of a surviving daemon running old code (issue #291).
///
/// Steps:
/// 1. Look up the daemon owning the active socket in the server registry and
///    send it SIGTERM (the daemon has a graceful SIGTERM handler).
/// 2. Wait for the listener to go away (bounded), escalating to SIGKILL only if
///    the process refuses to exit.
/// 3. Reap any leftover stale socket so a later launch binds cleanly.
pub async fn run_server_stop_command(force: bool, emit_json: bool) -> Result<()> {
    use std::time::{Duration, Instant};

    if !force {
        let msg = "`jcode server stop` terminates the daemon and drops any live headless/swarm sessions. \
Prefer `jcode server reload` to pick up an upgrade gracefully. \
Re-run with `--force` if you really want to stop the server.";
        if emit_json {
            println!(
                "{}",
                serde_json::json!({
                    "stopped": false,
                    "force_required": true,
                    "detail": msg,
                })
            );
        } else {
            eprintln!("{msg}");
        }
        return Ok(());
    }

    let socket = crate::server::socket_path();
    let had_listener = crate::server::has_live_listener(&socket).await;
    let server_info = crate::registry::find_server_by_socket_sync(&socket);

    #[derive(Serialize)]
    struct ServerStopReport {
        socket: String,
        had_listener: bool,
        signaled_pid: Option<u32>,
        stopped: bool,
        reaped_socket: bool,
        detail: String,
    }

    let mut signaled_pid: Option<u32> = None;
    let mut stopped = false;
    let detail: String;

    if let Some(info) = server_info.as_ref() {
        let pid = info.pid;
        if crate::platform::is_process_running(pid) {
            #[cfg(unix)]
            {
                // The daemon spawns detached with setsid(), so it leads its own
                // process group. Signal the group so any helper children exit too.
                match crate::server::owner_stop::stop(&socket, pid, "jcode server stop", true) {
                    Ok(()) => {
                        signaled_pid = Some(pid);
                        detail = format!("Sent SIGTERM to jcode server (pid {pid}).");
                    }
                    Err(e) => {
                        detail = format!("Failed to signal jcode server (pid {pid}): {e}");
                    }
                }
            }
            #[cfg(not(unix))]
            {
                match crate::platform::signal_detached_process_group(pid, 0) {
                    Ok(()) => {
                        signaled_pid = Some(pid);
                        detail = format!("Terminated jcode server (pid {pid}).");
                    }
                    Err(e) => {
                        detail = format!("Failed to terminate jcode server (pid {pid}): {e}");
                    }
                }
            }
        } else {
            detail = format!("Registered jcode server (pid {pid}) is not running.");
        }
    } else if had_listener {
        detail = "Found a live server socket with no registry entry.".to_string();
    } else {
        detail = "No running jcode server found.".to_string();
    }

    // Wait for the listener to disappear after signalling. Escalate to SIGKILL
    // once if the daemon does not exit within the graceful window.
    if signaled_pid.is_some() || had_listener {
        let deadline = Instant::now() + Duration::from_secs(5);
        #[cfg(unix)]
        let mut escalated = false;
        loop {
            let listener_gone = !crate::server::has_live_listener(&socket).await;
            let process_gone = signaled_pid
                .map(|pid| !crate::platform::is_process_running(pid))
                .unwrap_or(true);
            if listener_gone && process_gone {
                stopped = true;
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            #[cfg(unix)]
            if !escalated
                && Instant::now() + Duration::from_secs(2) >= deadline
                && let Some(pid) = signaled_pid
                && crate::platform::is_process_running(pid)
            {
                let _ = crate::platform::signal_detached_process_group(pid, libc::SIGKILL);
                escalated = true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    } else {
        stopped = true;
    }

    let reaped = crate::server::reap_stale_socket_if_dead(&socket).await;

    if emit_json {
        let report = ServerStopReport {
            socket: socket.display().to_string(),
            had_listener,
            signaled_pid,
            stopped,
            reaped_socket: reaped,
            detail: detail.clone(),
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        if !detail.is_empty() {
            println!("{detail}");
        }
        if stopped && signaled_pid.is_some() {
            println!("jcode server stopped.");
        } else if stopped && !had_listener && signaled_pid.is_none() {
        } else if !stopped {
            println!(
                "jcode server did not exit cleanly; it may still be shutting down. Re-run if needed."
            );
        }
        if reaped {
            println!("Cleared a stale jcode socket.");
        }
    }

    Ok(())
}

mod run_options;
pub(super) use run_options::{RunInput, RunPersistence, run_single_message_command};

mod run_output;
pub(super) use run_output::{RunFormat, RunOutput};
#[cfg(test)]
use run_output::{run_report_provider_name, run_single_message_with_agent};

/// Whether headless `jcode run` should load MCP servers from `~/.jcode/mcp.json`.
/// Enabled by default; set `JCODE_RUN_MCP=0` (or `false`/`off`/`no`) to skip MCP
/// registration for latency-sensitive scripting. (#390)
fn run_command_mcp_enabled() -> bool {
    jcode_env::var("JCODE_RUN_MCP")
        .ok()
        .map(|value| {
            let value = value.trim().to_ascii_lowercase();
            !matches!(value.as_str(), "0" | "false" | "off" | "no")
        })
        .unwrap_or(true)
}

/// Max time `jcode run` waits for cold-cache MCP servers to register their
/// tools before running the single turn. Override with `JCODE_RUN_MCP_WAIT_MS`
/// (0 disables the wait).
fn run_command_mcp_cold_wait() -> std::time::Duration {
    let ms = jcode_env::var("JCODE_RUN_MCP_WAIT_MS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(5000);
    std::time::Duration::from_millis(ms)
}

/// Returns the set of MCP servers configured for this run that have no usable
/// cached schema yet (cold cache). Advertise-early can only pre-register tools
/// for servers whose schemas are cached, so these are the servers whose tools
/// would otherwise miss the single-turn snapshot.
fn cold_cache_mcp_servers() -> Vec<String> {
    let config = crate::mcp::McpConfig::load();
    let cache = crate::mcp::McpSchemaCache::load();
    uncached_enabled_mcp_servers(&config, &cache)
}

fn uncached_enabled_mcp_servers(
    config: &crate::mcp::McpConfig,
    cache: &crate::mcp::McpSchemaCache,
) -> Vec<String> {
    config
        .servers
        .iter()
        .filter(|(name, cfg)| cfg.is_enabled() && cache.tools_for(name, cfg).is_none())
        .map(|(name, _)| name.clone())
        .collect()
}

#[cfg(test)]
#[path = "mcp_startup_tests.rs"]
mod mcp_startup_tests;

/// Bridge the cold-cache gap for `jcode run`: if any configured MCP server has
/// no cached schema, briefly poll the registry until its `mcp__*` tools appear
/// (or the budget elapses) so the single turn's locked tool snapshot includes
/// them. Warm caches return immediately because `cold_cache_mcp_servers` is
/// empty. (#390)
async fn wait_for_cold_cache_mcp_tools(registry: &crate::tool::Registry) {
    let cold_servers = cold_cache_mcp_servers();
    if cold_servers.is_empty() {
        return;
    }
    let budget = run_command_mcp_cold_wait();
    if budget.is_zero() {
        return;
    }
    crate::logging::info(&format!(
        "jcode run: waiting up to {}ms for cold-cache MCP server(s) to register tools: {}",
        budget.as_millis(),
        cold_servers.join(", ")
    ));
    let deadline = std::time::Instant::now() + budget;
    loop {
        let covered = cold_servers
            .iter()
            .all(|server| registry.has_mcp_tools_for_server(server));
        if covered {
            crate::logging::info(
                "jcode run: cold-cache MCP server(s) registered tools; proceeding",
            );
            return;
        }
        if std::time::Instant::now() >= deadline {
            crate::logging::warn(
                "jcode run: timed out waiting for cold-cache MCP server(s); \
                 their tools may be missing from this run",
            );
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

mod todo_followup;
use todo_followup::{
    RunAutoPokeFollowUp, RunSwarmWait, build_run_auto_poke_follow_up_from_todos,
    prepare_run_todo_follow_up, run_actionable_poke_message, run_blocked_notice,
    run_cannot_complete_notice, run_command_auto_poke_enabled, run_command_auto_poke_limit_reached,
    run_command_auto_poke_max_turns, run_goals, run_todos, run_turn_had_tool_calls,
    run_user_auth_notice, take_run_gate_digest_if_turn_ended, wait_for_run_swarm_members_live,
};
#[cfg(test)]
use todo_followup::{run_actionable_todos, take_run_gate_digest};

/// Legacy CLI adapters consume the payload even when an identity-aware peer
/// sends an explicit envelope. Unwrap iteratively to tolerate nested envelopes.
pub(super) fn unwrap_turn_event(
    mut event: crate::protocol::ServerEvent,
) -> crate::protocol::ServerEvent {
    while let crate::protocol::ServerEvent::TurnEvent { event: inner, .. } = event {
        event = *inner;
    }
    event
}

#[path = "commands_json_output.rs"]
mod json_output;
use json_output::*;
#[path = "commands/model_listing.rs"]
mod model_listing;

#[cfg(test)]
mod turn_envelope_tests;
pub use model_listing::run_model_command;

mod model_routes;
use model_routes::*;

#[cfg(test)]
#[path = "commands_tests.rs"]
mod tests;
