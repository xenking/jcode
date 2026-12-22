#![cfg_attr(test, allow(clippy::await_holding_lock))]

use anyhow::{Context, Result};
use std::io::IsTerminal;
use std::process::Stdio;
use std::time::Instant;

use super::args::client_transport::ServerlessTarget;
use super::args::{
    AmbientCommand, Args, AuthCommand, CloudCommand, CloudSessionsCommand, Command, MemoryCommand,
    ModelCommand, ProviderCommand, RestartCommand, ServerCommand, SessionCommand,
    TranscriptModeArg,
};
use crate::serverless_client::{exchange_grant, is_retryable_grant_exchange_error};
use crate::{
    agent, auth, build, provider_catalog, server, session, setup_hints, startup_profile, tui,
};

use super::{
    account, acp, commands, debug, hot_exec, login, output, provider_init, selfdev, terminal,
    tui_launch,
};
use crate::serverless_client::daemon_pool;
use provider_init::ProviderChoice;

#[path = "dispatch_debug_parent.rs"]
mod debug_parent;
mod run;
use debug_parent::*;
mod environment;
use environment::optional_env;
#[cfg(unix)]
use environment::validate_serverless_context_guard;

pub(crate) async fn run_main(mut args: Args) -> Result<()> {
    args.validate_run_options()?;
    if let Some(Command::UsageStats { json, since }) = &args.command {
        anyhow::ensure!(
            args.ssh.is_none(),
            "usage-stats reads this machine only and does not support --ssh"
        );
        return super::usage_stats::run(*json, *since);
    }
    adopt_runtime_handoff_env(args.command.as_ref());
    #[cfg(unix)]
    if let Some(Command::ApiBridge {
        require_serverless_context,
        ..
    }) = &args.command
    {
        validate_serverless_context_guard(*require_serverless_context, args.explicit_serverless())?;
    }
    arm_debug_client_parent_death_signal();
    if matches!(args.command, Some(Command::Review(_)))
        && (args.resume.is_some() || args.ssh.is_some())
    {
        anyhow::bail!("Git review does not support --resume or --ssh");
    }
    if args.ssh.is_some() {
        // A remote session ID and working directory belong to the remote host.
        // Do not run local resume lookup, provider bootstrap, or self-dev setup.
        // Keep the large SSH, replay and ambient UI futures out of the
        // dispatcher frame retained by every terminal and daemon.
        return Box::pin(super::ssh::run(args)).await;
    }
    // Import is a narrow stdin-only credential operation. Do not trigger config
    // migrations, provider discovery, or unrelated credential imports first.
    if let Some(Command::Auth(AuthCommand::Import { json, .. })) = &args.command {
        return super::auth_import::run(&args.provider, *json);
    }
    // Explicit MCP management is independent of provider profiles, sessions,
    // and the daemon. In particular, list must remain offline and scriptable.
    if matches!(args.command, Some(Command::Mcp { .. })) {
        let Some(Command::Mcp { action }) = args.command else {
            unreachable!("MCP command checked above");
        };
        return super::mcp::run(action).await;
    }
    // The standalone picker is the entire command, not a resume ID lookup.
    // In particular, cancelling it must not continue into provider/agent startup
    // with an empty session ID.
    if args.resume.as_deref() == Some("") {
        return tui_launch::list_sessions();
    }
    resolve_resume_arg(&mut args)?;

    // One-time config migration: users whose config.toml still carries the old
    // baked-in `swarm_spawn_mode = "visible"` default get flipped to the
    // current `inline` default. Cheap (single file read, marker-gated), and it
    // must run before the config cache is first populated.
    crate::config::Config::migrate_legacy_swarm_spawn_mode_once();
    crate::config::Config::migrate_idle_animation_off_once();
    crate::config::Config::migrate_legacy_dictation_timeout_once();

    if let Some(profile_name) = args
        .provider_profile
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        provider_catalog::apply_named_provider_profile_env(profile_name)?;
        crate::env::set_var("JCODE_PROVIDER_PROFILE_NAME", profile_name);
        crate::env::set_var("JCODE_PROVIDER_PROFILE_ACTIVE", "1");
        args.provider = provider_choice_for_named_profile(profile_name);
    }

    if let Some(tool_profile) = args.tool_profile.as_deref() {
        crate::env::set_var("JCODE_TOOL_PROFILE", tool_profile);
    }
    if let Some(tools) = args.tools.as_deref() {
        crate::env::set_var("JCODE_TOOLS", tools);
    }
    if let Some(disabled_tools) = args.disabled_tools.as_deref() {
        crate::env::set_var("JCODE_DISABLED_TOOLS", disabled_tools);
    }
    if args.disable_base_tools {
        crate::env::set_var("JCODE_DISABLE_BASE_TOOLS", "1");
    }
    if let Some(mcp_tools) = args.mcp_tools.as_deref() {
        crate::env::set_var("JCODE_MCP_TOOLS", mcp_tools);
    }
    if let Some(threshold) = args.mcp_tools_token_threshold {
        crate::env::set_var("JCODE_MCP_TOOLS_TOKEN_THRESHOLD", threshold.to_string());
    }
    if args.tool_profile.is_some()
        || args.tools.is_some()
        || args.disabled_tools.is_some()
        || args.disable_base_tools
        || args.mcp_tools.is_some()
        || args.mcp_tools_token_threshold.is_some()
    {
        crate::config::invalidate_config_cache();
    }

    if args.force_local_runtime() {
        if !args.has_socket_override() && daemon_pool::is_pool_path(&server::socket_path()) {
            crate::env::remove_var("JCODE_SOCKET");
        }
        crate::serverless_client::clear_serverless_env();
    }
    if let Some(owner) = hot_exec::take_local_resume(
        args.resume.as_deref(),
        args.force_local_runtime()
            && !args.has_socket_override()
            && matches!(args.command, None | Some(Command::SelfDev { build: false })),
    ) {
        // This is a runtime switch, not a shared-server reload. The old
        // serverless process can still be serving another attached window.
        if args.command.is_some() {
            crate::env::set_var(selfdev::CLIENT_SELFDEV_ENV, "1");
        }
        server::use_local_resume_socket();
        server_lifecycle::spawn_owned_server_with_announce(&args.provider, None, None, false)
            .await
            .context("F2 could not start the local daemon. No continuation was sent")?;
        return tui_launch::run_tui_client(tui_launch::TuiLaunchOptions {
            resume_session: args.resume,
            local_resume_from: Some(owner),
            ..Default::default()
        })
        .await;
    }
    let target = args.serverless_target(serverless_default_enabled);
    let use_serverless = target.is_some();
    let serverless_pending = if let Some(target) = target {
        prepare_serverless_transport(target, &args).await?
    } else {
        false
    };
    #[cfg(unix)]
    let explicit_serverless = args.explicit_serverless();
    match args.command {
        Some(Command::UsageStats { .. }) => {
            unreachable!("local usage report handled before runtime setup")
        }
        Some(Command::Mcp { action }) => super::mcp::run(action).await?,
        #[cfg(feature = "iroh")]
        Some(Command::Iroh { action }) => super::iroh::run(action).await?,
        Some(Command::Serve {
            replace,
            temporary_server,
            persistent_server,
            owner_pid,
            temp_idle_timeout_secs,
            server_name,
        }) => {
            let serve_start = Instant::now();
            let socket = server::socket_path();
            if daemon_pool::is_pool_path(&socket) {
                anyhow::ensure!(
                    temporary_server
                        && owner_pid.is_none()
                        && daemon_pool::selected(&socket)
                        && jcode_env::var(crate::serverless_client::SERVERLESS_GRANT_ENV)
                            .is_ok_and(|v| !v.trim().is_empty()),
                    "Reserved serverless daemon socket. Start a serverless client instead."
                );
            }
            crate::session::enable_daemon_snapshot_sharing();
            crate::agent::enable_daemon_tool_sharing();
            crate::env::set_var("JCODE_NON_INTERACTIVE", "1");
            if persistent_server {
                server::configure_persistent_server();
            } else if temporary_server {
                server::configure_temporary_server(owner_pid, temp_idle_timeout_secs);
            } else if server::socket_path_is_custom()
                || (jcode_env::var("JCODE_TEST_SESSION").as_deref() == Ok("1")
                    && jcode_env::var_os("JCODE_RUNTIME_DIR").is_some()
                    && crate::storage::running_with_sandboxed_home())
            {
                server::configure_private_server(owner_pid, temp_idle_timeout_secs);
            } else {
                server::restore_legacy_server_lifetime(&server::socket_path());
            }
            // A launchd KeepAlive agent sets this. It restarts the process on
            // every exit, so the start waits instead of fighting a daemon a
            // client started or undoing an owner stop.
            if jcode_env::var("JCODE_SERVE_SUPERVISED").as_deref() == Ok("1")
                && !(replace || temporary_server)
            {
                server_lifecycle::await_supervised_turn().await;
            }
            // Desktop can start the daemon without launching a TUI. The helper
            // checks the sandbox and temporary scope set above.
            commands::ensure_menubar_helper_running();
            let provider_start = Instant::now();
            let provider =
                provider_init::init_provider_for_serve(&args.provider, args.model.as_deref())
                    .await?;
            let provider_ms = provider_start.elapsed().as_millis();
            let server_new_start = Instant::now();
            let server = server_lifecycle::with_harness(
                server::Server::new_with_name(provider, server_name),
                !temporary_server,
            );
            let server_new_ms = server_new_start.elapsed().as_millis();
            crate::logging::info(&format!(
                "[TIMING] serve bootstrap: provider_init={}ms, server_new={}ms, before_run={}ms",
                provider_ms,
                server_new_ms,
                serve_start.elapsed().as_millis()
            ));
            let _persistence = crate::start_daemon_writeback();
            let replace = replace || jcode_env::var("JCODE_SERVE_REPLACE").as_deref() == Ok("1");
            server
                .run_with_replace(replace && !temporary_server)
                .await?;
        }
        Some(Command::Acp { session_env }) => {
            acp::run_acp_command(
                args.provider,
                args.model.clone(),
                args.provider_profile.clone(),
                args.tool_profile.is_some(),
                session_env,
            )
            .await?;
        }
        Some(Command::Connect) => {
            tui_launch::run_client().await?;
        }
        #[cfg(unix)]
        Some(Command::ApiBridge {
            api_socket,
            stdio,
            cleanup_on_eof,
            require_serverless_context,
        }) => {
            validate_serverless_context_guard(require_serverless_context, explicit_serverless)?;
            if stdio || explicit_serverless {
                if stdio {
                    crate::env::set_var("JCODE_NON_INTERACTIVE", "1");
                }
                // Explicit sockets and SSH tunnels must also fail closed:
                // absence of a remote daemon never permits local inference.
                prepare_api_daemon(
                    explicit_serverless,
                    server_is_running(),
                    spawn_server(
                        &args.provider,
                        args.model.as_deref(),
                        args.provider_profile.as_deref(),
                    ),
                )
                .await?;
            }
            if stdio {
                jcode_harness_api_server::run_bridge_stdio_with_cleanup(
                    jcode_harness_api_server::legacy_socket_path(),
                    cleanup_on_eof,
                )
                .await?;
                return Ok(());
            }
            // The daemon must be up for the bridge to translate onto, and a
            // user running this to try the SDK has usually never started one.
            // Starting it here turns "connection refused, good luck" into a
            // working socket.
            //
            // Local mode is best-effort: a spawn can legitimately fail while a
            // usable daemon exists (another build already holds the runtime
            // dir, say). Aborting then would leave the SDK with no endpoint
            // over a daemon that was fine, so report and listen anyway. If the
            // daemon really is absent, per-client dials fail with a message
            // naming the socket, which is the smaller and more accurate error.
            if !explicit_serverless
                && let Err(error) = spawn_server(
                    &args.provider,
                    args.model.as_deref(),
                    args.provider_profile.as_deref(),
                )
                .await
            {
                eprintln!("api-bridge: could not start the jcode server: {error:#}");
                eprintln!("api-bridge: continuing; an already-running server will still be used");
            }
            let api_socket = api_socket
                .map(std::path::PathBuf::from)
                .unwrap_or_else(jcode_harness_api_server::api_socket_path);
            let legacy_socket = jcode_harness_api_server::legacy_socket_path();
            jcode_harness_api_server::run_bridge(api_socket, legacy_socket).await?;
        }
        Some(Command::Server { action }) => match action {
            #[cfg(unix)]
            ServerCommand::Stdio => {
                crate::env::set_var("JCODE_NON_INTERACTIVE", "1");
                tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    spawn_server_with_executable(
                        &args.provider,
                        args.model.as_deref(),
                        args.provider_profile.as_deref(),
                        Some(std::env::current_exe()?),
                    ),
                )
                .await
                .map_err(|_| {
                    anyhow::anyhow!("server stdio: timed out starting the remote daemon")
                })??;
                super::ssh_transport::run_stdio(server::socket_path()).await?;
            }
            ServerCommand::Start { json } => {
                spawn_server(
                    &args.provider,
                    args.model.as_deref(),
                    args.provider_profile.as_deref(),
                )
                .await?;
                if json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "status": "running",
                        })
                    );
                } else {
                    println!("Jcode server is running.");
                }
            }
            ServerCommand::ExecWorker {
                connect,
                session,
                grant,
                workdir,
                env_name,
                persist,
            } => {
                crate::env::set_var("JCODE_NON_INTERACTIVE", "1");
                if let Some(name) = env_name {
                    crate::env::set_var(crate::tool::remote_exec::ENV_NAME_ENV, name);
                }
                if let Some(addr) = connect {
                    let session_id = session
                        .ok_or_else(|| anyhow::anyhow!("--session is required with --connect"))?;
                    let explicit_grant = grant.or_else(|| optional_env("JCODE_TENANT_GRANT"));
                    loop {
                        // Without an explicit grant, mint one from the signed-in
                        // Jcode account (same tenant as the session owner).
                        let grant_token = match &explicit_grant {
                            Some(grant) => Ok(grant.clone()),
                            None => {
                                let token = crate::subscription_catalog::configured_api_key()
                                    .ok_or_else(|| {
                                        anyhow::anyhow!(
                                            "--grant (or JCODE_TENANT_GRANT) is required with --connect unless signed in (`jcode account login`)"
                                        )
                                    })?;
                                exchange_grant(&addr, &token, "anthropic", Default::default())
                                    .await
                                    .map(|exchange| exchange.grant)
                            }
                        };
                        let result = match grant_token {
                            Ok(grant) => {
                                crate::tool::remote_exec::connect_worker_to_gateway(
                                    &addr,
                                    &session_id,
                                    &grant,
                                    workdir.as_deref(),
                                )
                                .await
                            }
                            Err(error) if !is_retryable_grant_exchange_error(&error) => {
                                return Err(error);
                            }
                            Err(error) => Err(error),
                        };
                        if !persist {
                            result?;
                            break;
                        }
                        match result {
                            Ok(()) => eprintln!("execution worker disconnected; reconnecting"),
                            Err(error) => eprintln!("execution worker error: {error:#}; retrying"),
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    }
                } else {
                    crate::tool::remote_exec::run_worker_stdio().await?;
                }
            }
            ServerCommand::ServerlessGateway {
                bind,
                storage_root,
                auth_proxy,
            } => {
                let bind_addr: std::net::SocketAddr = bind
                    .or_else(|| optional_env("JCODE_GATEWAY_BIND"))
                    .unwrap_or_else(|| "0.0.0.0:8788".to_string())
                    .parse()
                    .context("invalid gateway bind address")?;
                let storage_root = storage_root
                    .or_else(|| {
                        jcode_env::var_os("JCODE_GATEWAY_STORAGE_ROOT")
                            .map(std::path::PathBuf::from)
                    })
                    .unwrap_or_else(|| std::path::PathBuf::from("/var/lib/jcode-serverless"));
                let proxy_endpoint = auth_proxy
                    .or_else(|| optional_env("JCODE_AUTH_PROXY_URL"))
                    .unwrap_or_else(|| "http://127.0.0.1:8787".to_string());
                let signing_key = crate::serverless::SecretString::new(
                    jcode_env::var("JCODE_PROXY_SIGNING_KEY")
                        .context("JCODE_PROXY_SIGNING_KEY is required")?,
                );
                let signer = crate::serverless::auth_proxy::TenantGrantSigner::new(signing_key);
                let provider_factory = crate::serverless_runtime::byok_provider_factory();
                let gw = crate::serverless_runtime::start_agent_gateway(
                    bind_addr,
                    storage_root,
                    proxy_endpoint,
                    signer,
                    provider_factory,
                )
                .await?;
                eprintln!(
                    "jcode serverless-gateway (agent runtime) listening on {}",
                    gw.addr()
                );
                tokio::signal::ctrl_c().await?;
            }
            ServerCommand::Keepalive => {
                run_server_keepalive(
                    &args.provider,
                    args.model.as_deref(),
                    args.provider_profile.as_deref(),
                )
                .await?;
            }
            ServerCommand::Promote { version, json } => {
                commands::run_server_promote_command(version.as_deref(), json)?;
            }
            ServerCommand::Reload { force, json } => {
                commands::run_server_reload_command(force, json).await?;
            }
            ServerCommand::Stop { force, json } => {
                commands::run_server_stop_command(force, json).await?;
            }
        },
        Some(Command::Run {
            effort,
            message,
            video,
            json,
            ndjson,
            output_last_message,
            ephemeral,
        }) => {
            run::run_one_shot(
                args.provider,
                args.model.as_deref(),
                args.provider_profile.as_deref(),
                commands::RunPersistence::from_args(args.resume.as_deref(), ephemeral),
                effort.as_deref(),
                commands::RunPrompt::load(commands::RunInput::from(message).read()?, &video)?,
                commands::RunOutput {
                    format: if json {
                        commands::RunFormat::Json
                    } else if ndjson {
                        commands::RunFormat::Ndjson
                    } else {
                        commands::RunFormat::Plain
                    },
                    last_message: output_last_message.as_deref(),
                },
            )
            .await?;
        }
        Some(Command::Review(review)) => {
            super::review::run(review, &args.provider, args.model.as_deref()).await?;
        }
        Some(Command::Login {
            provider: login_provider,
            account,
            no_browser,
            print_auth_url,
            callback_url,
            auth_code,
            json,
            complete,
            flow_id,
            cancel,
            no_validate,
            device_code,
            from_app,
            google,
            api_base,
            api_key,
            api_key_env,
            region,
        }) => {
            let mut options = login::LoginOptions {
                no_browser,
                print_auth_url,
                callback_url,
                auth_code,
                json,
                complete,
                flow_id,
                cancel,
                no_validate,
                device_code,
                import_local_app: from_app,
                openai_compatible_api_base: api_base,
                openai_compatible_api_key: api_key,
                openai_compatible_api_key_env: api_key_env,
                openai_compatible_default_model: args.model.clone(),
                region,
                ..Default::default()
            };
            google.apply(&mut options)?;
            login::run_login(
                &login_provider.unwrap_or(args.provider),
                account.as_deref(),
                options,
            )
            .await?;
        }
        Some(Command::Account { action }) => match action {
            super::args::AccountCommand::Login { no_browser } => {
                account::run_login(no_browser).await?
            }
            super::args::AccountCommand::Status { json } => account::run_status(json).await?,
            super::args::AccountCommand::Manage => account::run_manage().await?,
            super::args::AccountCommand::Logout => account::run_logout().await?,
        },
        Some(Command::Mobile { action }) => account::run_mobile(action).await?,
        Some(Command::Repl) => {
            let (provider, registry) =
                provider_init::init_provider_and_registry(&args.provider, args.model.as_deref())
                    .await?;
            let mut agent = agent::Agent::new(provider, registry);
            agent.repl().await?;
        }
        Some(Command::Update {
            channel,
            prerelease,
            stable,
            set_channel_only,
        }) => {
            let resolved_channel = if prerelease {
                Some("preview")
            } else if stable {
                Some("stable")
            } else {
                channel.as_deref()
            };
            hot_exec::run_update(resolved_channel, set_channel_only)?;
        }
        Some(Command::Version { json }) => {
            commands::run_version_command(json)?;
        }
        #[cfg(unix)]
        Some(Command::Rollout(args)) => super::rollout_host::run_cli(args)?,
        Some(Command::Usage {
            json,
            requests,
            dump_redacted,
        }) => {
            commands::run_usage_command(json, requests, dump_redacted).await?;
        }
        Some(Command::Stats {
            json,
            days,
            sessions,
            by_session,
            api_socket,
            ..
        }) => {
            tokio::task::spawn_blocking(move || {
                super::stats::run(json, days, sessions, by_session, api_socket)
            })
            .await??;
        }
        Some(Command::Titles { action }) => {
            commands::run_titles_command(action).await?;
        }
        Some(Command::Routing { action }) => super::routing::run(action)?,
        Some(Command::Telemetry(action)) => super::telemetry::run(action)?,
        Some(Command::SelfDev { build }) => {
            selfdev::run_self_dev(build, args.resume, serverless_pending, args.model).await?;
        }
        Some(Command::Debug {
            command,
            arg,
            session,
            socket,
            wait,
        }) => {
            debug::run_debug_command(&command, &arg, session, socket, wait).await?;
        }
        Some(Command::Auth(subcmd)) => match subcmd {
            AuthCommand::Import { .. } => unreachable!("auth import handled before bootstrap"),
            AuthCommand::Status { json } => commands::run_auth_status_command(json)?,
            AuthCommand::Keys { action } => super::login::run_keys_command(action)?,
            AuthCommand::Doctor {
                provider,
                validate,
                json,
            } => {
                let provider_arg = auth_doctor_provider_arg(provider.as_deref(), &args.provider);
                commands::run_auth_doctor_command(provider_arg, validate, json).await?
            }
        },
        Some(Command::Provider(subcmd)) => match subcmd {
            ProviderCommand::List { json } => {
                commands::run_provider_list_command(json)?;
            }
            ProviderCommand::Current { json } => {
                commands::run_provider_current_command(&args.provider, args.model.as_deref(), json)
                    .await?;
            }
            ProviderCommand::Add {
                name,
                base_url,
                model,
                context_window,
                api_key_env,
                api_key,
                api_key_stdin,
                no_api_key,
                auth,
                auth_header,
                env_file,
                set_default,
                overwrite,
                provider_routing,
                model_catalog,
                json,
            } => {
                commands::run_provider_add_command(commands::ProviderAddOptions {
                    name,
                    base_url,
                    model,
                    context_window,
                    api_key_env,
                    api_key,
                    api_key_stdin,
                    no_api_key,
                    auth,
                    auth_header,
                    env_file,
                    set_default,
                    overwrite,
                    provider_routing,
                    model_catalog,
                    json,
                })?;
            }
        },
        Some(Command::Memory(subcmd)) => {
            commands::run_memory_command(map_memory_subcommand(subcmd)).await?;
        }
        Some(Command::Session(subcmd)) => match subcmd {
            SessionCommand::Rename {
                session,
                name,
                clear,
                json,
            } => commands::run_session_rename_command(&session, name.as_deref(), clear, json)?,
        },
        Some(Command::Ambient(subcmd)) => {
            Box::pin(commands::run_ambient_command(map_ambient_subcommand(
                subcmd,
            )))
            .await?;
        }
        Some(Command::Cloud(CloudCommand::Sessions { action })) => {
            commands::run_cloud_command(commands::CloudSubcommand::Sessions(
                map_cloud_sessions_subcommand(action),
            ))?;
        }
        Some(Command::Cloud(subcmd)) => {
            super::cloud_move::run_cli(subcmd)?;
        }
        Some(Command::Pair {
            list,
            revoke,
            harness,
        }) => {
            commands::run_pair_command(list, revoke, harness)?;
        }
        Some(Command::Permissions) => {
            tui::permissions::run_permissions()?;
        }
        Some(Command::Transcript {
            text,
            mode,
            session,
        }) => {
            commands::run_transcript_command(text, map_transcript_mode(mode), session).await?;
        }
        Some(Command::Companion {
            status,
            no_voice,
            no_voice_waveform,
            no_voice_notifications,
            no_jarvis_fn_key,
            no_jarvis_fn_launch,
            no_open,
            no_spawn_terminal,
            no_lid,
            no_browser_updates,
        }) => {
            commands::run_companion_command(
                status,
                commands::CompanionFlags {
                    no_voice,
                    no_voice_waveform,
                    no_voice_notifications,
                    no_jarvis_fn_key,
                    no_jarvis_fn_launch,
                    no_open,
                    no_spawn_terminal,
                    no_lid,
                    no_browser_updates,
                },
            )
            .await?;
        }
        Some(Command::Dictate { r#type }) => {
            commands::run_dictate_command(r#type).await?;
        }
        Some(Command::SetupHotkey {
            listen_macos_hotkey,
            notify_cli_launch,
            listen_windows_hotkey,
            uninstall,
        }) => {
            // Stale hooks from older versions land here; they must stay a no-op.
            if notify_cli_launch.is_some() {
                setup_hints::remove_legacy_cli_launch_hooks();
                return Ok(());
            }
            setup_hints::run_setup_hotkey(listen_macos_hotkey, listen_windows_hotkey, uninstall)?;
        }
        Some(Command::SetupLauncher) => {
            setup_hints::run_setup_launcher()?;
        }
        Some(Command::Browser { action, browser }) => {
            commands::run_browser(&action, browser.as_deref()).await?;
        }
        Some(Command::Replay {
            session,
            swarm,
            export,
            speed,
            timeline,
            auto_edit,
            video,
            cols,
            rows,
            fps,
            centered,
            no_centered,
        }) => {
            let centered_override = if centered {
                Some(true)
            } else if no_centered {
                Some(false)
            } else {
                None
            };
            Box::pin(tui_launch::run_replay_command(
                &session,
                swarm,
                export,
                auto_edit,
                speed,
                timeline.as_deref(),
                video.as_deref(),
                cols,
                rows,
                fps,
                centered_override,
            ))
            .await?;
        }
        Some(Command::Model(subcmd)) => match subcmd {
            ModelCommand::List {
                json,
                verbose,
                efforts,
            } => {
                commands::run_model_command(
                    &args.provider,
                    args.model.as_deref(),
                    json,
                    verbose,
                    efforts,
                )
                .await?;
            }
        },
        Some(Command::ProviderTestCoverage {
            provider_query,
            model_query,
            coverage_file,
            coverage_limit,
        }) => {
            let coverage_path = coverage_file.as_deref().map(std::path::Path::new);
            let colorize = std::io::stdout().is_terminal()
                && jcode_env::var_os("NO_COLOR").is_none()
                && jcode_env::var_os("JCODE_NO_COLOR").is_none();
            if let Some(provider) = provider_query {
                let model = model_query
                    .or_else(|| args.model.clone())
                    .unwrap_or_else(|| "*".to_string());
                let report = crate::live_tests::format_provider_test_coverage_report(
                    &provider,
                    &model,
                    coverage_path,
                );
                print_provider_test_coverage_report(&report, colorize);
            } else {
                let (coverage, path) = crate::live_tests::load_coverage(coverage_path)?;
                let summary = crate::live_tests::strict_live_provider_model_coverage_summary(
                    &coverage,
                    path.display().to_string(),
                );
                let report = crate::live_tests::format_strict_live_provider_model_coverage_summary(
                    &summary,
                    coverage_limit,
                );
                print_provider_test_coverage_report(&report, colorize);
            }
        }
        Some(Command::ProviderDoctor {
            provider,
            tier,
            json,
        }) => {
            crate::cli::provider_doctor::run_provider_doctor_command(
                &provider,
                args.model.as_deref(),
                &tier,
                json,
            )
            .await?;
        }
        Some(Command::AuthTest {
            login,
            all_configured,
            no_smoke,
            no_tool_smoke,
            prompt,
            json,
            output,
            coverage,
            context_audit,
            coverage_file,
            coverage_limit,
        }) => {
            if coverage {
                commands::run_auth_test_coverage_command(
                    json,
                    output.as_deref(),
                    coverage_file.as_deref(),
                    coverage_limit,
                )?;
            } else if context_audit {
                commands::run_auth_test_context_audit_command(
                    &args.provider,
                    all_configured,
                    json,
                    output.as_deref(),
                )
                .await?;
            } else {
                commands::run_auth_test_command(
                    &args.provider,
                    args.model.as_deref(),
                    login,
                    all_configured,
                    no_smoke,
                    no_tool_smoke,
                    prompt.as_deref(),
                    json,
                    output.as_deref(),
                )
                .await?;
            }
        }
        Some(Command::Restart { action }) => match action {
            RestartCommand::Save { auto_restore } => {
                commands::run_restart_save_command(auto_restore).await?
            }
            RestartCommand::Restore => commands::run_restart_restore_command()?,
            RestartCommand::Status => commands::run_restart_status_command()?,
            RestartCommand::Clear => commands::run_restart_clear_command()?,
        },
        Some(Command::Menubar { ensure, once, json }) => {
            if ensure {
                commands::ensure_menubar_helper_running();
            } else {
                commands::run_menubar_command(once, json)?;
            }
        }
        None => {
            run_default_command(args, use_serverless, serverless_pending).await?;
        }
    }

    Ok(())
}

/// Take the daemon-private exec-handoff variables out of this process
/// environment before anything can spawn a child.
///
/// `serve` is the only process a reload hands a target to, so it consumes them
/// into its immutable identity here (this is the capture every later pong and
/// rollout decision reads). Every other invocation merely inherited them from a
/// parent that was itself a daemon child; a stale target describes another
/// image and must never reject a CLI, so those are ignored outright.
fn adopt_runtime_handoff_env(command: Option<&Command>) {
    use crate::build::runtime_generation;
    if matches!(command, Some(Command::Serve { .. })) {
        if let Err(error) = runtime_generation::serving_identity(jcode_build_meta::git_hash()) {
            crate::logging::warn(&format!(
                "runtime handoff: serving identity unknown: {error:#}"
            ));
        } else if let Some(warning) = runtime_generation::identity_warning() {
            crate::logging::warn(&format!(
                "runtime handoff: dropped the inherited runtime target: {warning}"
            ));
        }
    }
    runtime_generation::forget_inherited_handoff_env();
}

/// Transport for `--provider-profile <name>` (issue #1560: this used to force
/// OpenAI-compatible unconditionally). Anthropic-compatible profiles go
/// through `Auto`, the same path as `default_provider = "<name>"`: the env
/// applied by `apply_named_provider_profile_env` already selects the
/// Anthropic Messages runtime with the profile's base URL and auth, while
/// `AnthropicApi` would pin an Anthropic API-key credential the profile may
/// not have (e.g. `auth = "none"`).
#[path = "dispatch/named_profiles.rs"]
mod named_profiles;
use named_profiles::provider_choice_for_named_profile;
#[cfg(test)]
use named_profiles::provider_choice_for_named_profile_in;

fn ensure_serverless_runtime_tunnel(host: &str) -> Result<String> {
    const LOCAL_SOCK: &str = "/tmp/jcode-runtime-1.sock";
    const REMOTE_SOCK: &str = "/tmp/jcode-runtime-1.sock";
    const WORKER_PORT: u16 = 19788;

    // 1. Ensure local exec-worker TCP bridge is listening on 127.0.0.1:19788.
    if std::net::TcpStream::connect(("127.0.0.1", WORKER_PORT)).is_err() {
        let home = jcode_env::var("HOME").unwrap_or_else(|_| "/home/jeremy".to_string());
        let bridge = std::path::PathBuf::from(&home).join(".local/bin/jcode-local-exec-bridge.py");
        if bridge.exists() {
            if let Err(error) = jcode_env::command("python3")
                .arg(&bridge)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                crate::logging::warn(&format!("Cannot start local execution bridge: {error}"));
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }

    // 2. Ensure SSH tunnel to runtime-1 is forwarding the Unix socket + reverse worker port.
    #[cfg(unix)]
    let tunnel_alive = std::os::unix::net::UnixStream::connect(LOCAL_SOCK).is_ok();
    #[cfg(not(unix))]
    let tunnel_alive = false;

    if !tunnel_alive {
        if let Err(error) = std::fs::remove_file(LOCAL_SOCK)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error).context("Cannot remove stale serverless tunnel socket");
        }
        let status = jcode_env::command("ssh")
            .args([
                "-fN",
                "-o",
                "StrictHostKeyChecking=accept-new",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "ServerAliveInterval=30",
                "-L",
                &format!("{LOCAL_SOCK}:{REMOTE_SOCK}"),
                "-R",
                &format!("{WORKER_PORT}:127.0.0.1:{WORKER_PORT}"),
                host,
            ])
            .status()
            .with_context(|| format!("failed to start SSH tunnel to serverless runtime {host}"))?;
        if !status.success() {
            anyhow::bail!("SSH tunnel to serverless runtime {host} exited with {status}");
        }
    }

    Ok(LOCAL_SOCK.to_string())
}

fn auth_doctor_provider_arg<'a>(
    positional_provider: Option<&'a str>,
    global_provider: &'a ProviderChoice,
) -> Option<&'a str> {
    positional_provider.or_else(|| {
        if *global_provider == ProviderChoice::Auto {
            None
        } else {
            Some(global_provider.as_arg_value())
        }
    })
}

mod resume;
use resume::resolve_resume_arg;
#[cfg(test)]
use resume::{ResumeResolutionFailureAction, resolve_resume_id, resume_resolution_failure_action};

mod subcommand_mapping;
use subcommand_mapping::*;

async fn run_default_command(
    args: Args,
    use_serverless: bool,
    serverless_pending: bool,
) -> Result<()> {
    startup_profile::mark("run_main_none_branch");
    // The TUI's first frame reads the auth snapshot (welcome/onboarding gate).
    // Probe it now on a side thread so it overlaps the setup work below.
    crate::auth::AuthStatus::prewarm_fast_in_background();

    let explicit_provider_or_model = args.provider != ProviderChoice::Auto
        || args.model.is_some()
        || args.provider_profile.is_some();
    let explicit_tool_options = args.tool_profile.is_some()
        || args.tools.is_some()
        || args.disabled_tools.is_some()
        || args.disable_base_tools;
    if !use_serverless
        && args.resume.is_none()
        && args.worktree.is_none()
        && !explicit_provider_or_model
        && !explicit_tool_options
        && commands::maybe_run_pending_restart_restore_on_startup().await?
    {
        return Ok(());
    }

    let startup_hints = if args.fresh_spawn {
        None
    } else {
        setup_hints::maybe_show_setup_hints()
            .or_else(|| {
                setup_hints::maybe_show_keymap_conflict_hint(&crate::config::config().keybindings)
            })
            .or_else(setup_hints::maybe_show_glyph_safe_notice)
    };
    startup_profile::mark("setup_hints");

    // Best-effort: make sure the macOS menu bar session-count indicator is
    // running so it shows up automatically for every macOS user.
    commands::ensure_menubar_helper_running();

    if args.resume.is_none() {
        terminal::show_crash_resume_hint();
    }
    startup_profile::mark("crash_resume_hint");

    let cwd = std::env::current_dir()?;
    let in_jcode_repo = build::is_jcode_repo(&cwd);
    startup_profile::mark("is_jcode_repo");
    let already_in_selfdev = crate::cli::selfdev::client_selfdev_requested();

    // Record where this interactive launch happened so the system-wide launch
    // hotkeys can reopen jcode in the last project directory (Cmd+') and the
    // last jcode repo for self-dev (Cmd+Shift+'). Best-effort; ignored unless a
    // real TTY and not a fresh-spawn re-entry.
    if !args.fresh_spawn && std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        let repo_dir = build::get_repo_dir();
        setup_hints::record_launch_dirs(&cwd, repo_dir.as_deref());
    }

    if in_jcode_repo && !already_in_selfdev && !args.no_selfdev {
        output::stderr_info("📍 Detected jcode repository - enabling self-dev mode");
        output::stderr_info("   Using shared server with self-dev session mode");
        output::stderr_info("   (use --no-selfdev to disable auto-detection)");
        output::stderr_blank_line();

        crate::env::set_var(selfdev::CLIENT_SELFDEV_ENV, "1");
        crate::cli::proctitle::set_initial_title(&args);
    }

    startup_profile::mark("client_mode_start");
    let mut server_running = if args.fresh_spawn {
        true
    } else if serverless_pending {
        false
    } else {
        server_is_running().await
    };
    startup_profile::mark("server_check");

    if !server_running && !serverless_pending {
        server_running = wait_for_existing_reload_server("client startup").await;
    }

    if !server_running && !serverless_pending && jcode_env::var("JCODE_RESUMING").is_ok() {
        server_running = wait_for_resuming_server(
            "client startup without reload marker",
            std::time::Duration::from_secs(5),
        )
        .await;
    }

    let initial_model_spec = if serverless_pending {
        // The same model spec the gateway would have consumed at serve
        // startup now goes to this session's provider fork only.
        args.model.clone()
    } else if server_running {
        client_initial_model_spec(
            &args.provider,
            args.model.as_deref(),
            args.provider_profile.as_deref(),
        )
    } else {
        None
    };

    if server_running && explicit_provider_or_model && initial_model_spec.is_none() {
        output::stderr_info(
            "Server already running; provider-only flags without --model only apply when starting a new server.",
        );
        output::stderr_info(format!(
            "Current server settings control `/model`. Pass `--model <id>` or restart server to apply: --provider {}",
            args.provider.as_arg_value(),
        ));
    }

    if server_running && explicit_tool_options {
        output::stderr_info(
            "Server already running; tool flags only apply when starting a new server. Restart server or edit [tools] in config.toml to change the active toolset.",
        );
    }

    if !server_running && !serverless_pending {
        // No live server and no in-flight reload/resume. If a dead socket was
        // left behind by a crashed or upgraded daemon, reap it now so the spawn
        // below binds cleanly instead of wedging the client in a connect-retry
        // loop against a stale socket (issues #277/#291). This only removes a
        // socket that has no live listener AND whose daemon lock is free, so it
        // can never disturb a running server.
        if server::reap_stale_socket_if_dead(&server::socket_path()).await {
            output::stderr_info("Removed a stale jcode socket from a previous server.");
        }
        // Dead servers leave their registry entries behind, the Windows analog
        // of a stale socket file (issue #1887). Prune them before the spawn so
        // this cannot race the new server's own registration.
        if let Ok(mut registry) = crate::registry::ServerRegistry::load().await
            && let Err(error) = registry.cleanup_stale().await
        {
            crate::logging::warn(&format!(
                "Cannot clean stale server registry entries: {error}"
            ));
        }

        maybe_prompt_server_bootstrap_login(&args.provider).await?;
        spawn_server(
            &args.provider,
            args.model.as_deref(),
            args.provider_profile.as_deref(),
        )
        .await?;
    }

    startup_profile::mark("pre_tui_client");
    if jcode_env::var("JCODE_RESUMING").is_err() && server_running {
        output::stderr_info("Connecting to server...");
    }
    tui_launch::run_tui_client(tui_launch::TuiLaunchOptions {
        resume_session: args.resume,
        local_resume_from: None,
        startup_hints,
        server_spawning: !server_running,
        fresh_spawn: args.fresh_spawn,
        remote_working_dir: args.remote_working_dir,
        onboarding_sim: args.onboarding_sim,
        update_sim: args.update_sim,
        initial_model_spec,
    })
    .await?;

    Ok(())
}

fn client_initial_model_spec(
    provider: &ProviderChoice,
    model: Option<&str>,
    provider_profile: Option<&str>,
) -> Option<String> {
    let model = model.map(str::trim).filter(|m| !m.is_empty())?;
    if model.contains(':') {
        return Some(model.to_string());
    }
    if let Some(profile) = provider_profile.map(str::trim).filter(|p| !p.is_empty()) {
        return Some(format!("{profile}:{model}"));
    }
    if *provider != ProviderChoice::Auto {
        return Some(format!("{}:{model}", provider.as_arg_value()));
    }
    Some(model.to_string())
}

fn print_provider_test_coverage_report(report: &str, colorize: bool) {
    if colorize {
        print!(
            "{}",
            crate::live_tests::colorize_provider_test_coverage_output(report)
        );
    } else {
        print!("{}", report);
    }
}

mod server_lifecycle;
#[cfg(unix)]
use server_lifecycle::prepare_api_daemon;
pub(crate) use server_lifecycle::spawn_owned_server;
#[cfg(test)]
use server_lifecycle::{
    ServerLifetime, serve_subcommand_args, server_is_running_at,
    should_detect_cli_bootstrap_credentials, wait_for_reloading_server,
};
use server_lifecycle::{
    await_serverless_startup, run_server_keepalive, spawn_server_with_executable,
    wait_for_existing_reload_server,
};
pub(crate) use server_lifecycle::{
    maybe_prompt_server_bootstrap_login, server_is_running, spawn_server, wait_for_resuming_server,
};
#[cfg(all(test, unix))]
use server_lifecycle::{spawn_lock_path, try_acquire_spawn_lock};

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod dispatch_tests;

mod serverless_transport;
use serverless_transport::{prepare_serverless_transport, serverless_default_enabled};
/// Whether a launch should opt into serverless because the user's default
/// (`features.serverless` or `JCODE_SERVERLESS`) is on. An explicit
/// `--no-serverless` always wins over the default.
#[cfg(test)]
fn should_default_to_serverless(
    explicit_serverless: bool,
    no_serverless: bool,
    has_command: bool,
    has_socket: bool,
    default_enabled: impl FnOnce() -> bool,
) -> bool {
    crate::session_policy::should_default_to_serverless(
        explicit_serverless,
        no_serverless,
        has_command,
        has_socket,
        default_enabled,
    )
}
