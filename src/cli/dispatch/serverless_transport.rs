use super::{
    Args, Command, ServerlessTarget, await_serverless_startup, ensure_serverless_runtime_tunnel,
    optional_env, server_lifecycle::spawn_owned_server_with_announce,
};
use crate::server;
use anyhow::{Context, Result};
use std::time::Duration;

/// How long an interactive launch waits on the gateway before falling back to
/// a local runtime. Kept well under the overall startup timeout.
const SERVERLESS_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(8);
const SERVERLESS_EXCHANGE_NETWORK_WAIT: Duration = Duration::from_secs(30);

pub(super) fn serverless_exchange_network_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.to_string().starts_with("timed out reaching ")
            || cause
                .downcast_ref::<reqwest::Error>()
                .is_some_and(|e| e.status().is_none() && !e.is_builder())
            || crate::network_retry::classify_network_interruption(cause).is_some()
    })
}

pub(super) fn serverless_default_enabled(has_cli_url: bool) -> bool {
    match optional_env("JCODE_SERVERLESS")
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("0" | "false" | "no" | "off") => false,
        Some("1" | "true" | "yes" | "on") => true,
        // The fork ships no default gateway: only a configured URL selects one.
        // A saved `features.serverless` alone would make every bare launch fail.
        _ => {
            has_cli_url
                || optional_env(crate::serverless_client::SERVERLESS_URL_ENV)
                    .is_some_and(|url| !url.trim().is_empty())
        }
    }
}

/// Return whether the terminal must wait for background startup before connecting.
pub(super) async fn prepare_serverless_transport(
    target: ServerlessTarget<'_>,
    args: &Args,
) -> Result<bool> {
    crate::env::set_var("JCODE_SERVERLESS_RUNTIME", "serverless");
    match target {
        ServerlessTarget::ExistingSocket => {}
        ServerlessTarget::Ssh(host) => {
            server::set_socket_path(&ensure_serverless_runtime_tunnel(host)?);
        }
        ServerlessTarget::Gateway(url) => {
            let configured = optional_env(crate::serverless_client::SERVERLESS_URL_ENV);
            let url = url
                .or(configured.as_deref())
                .filter(|url| !url.trim().is_empty())
                .context("--serverless requires --serverless-url or JCODE_SERVERLESS_URL")?;
            let headless = matches!(args.command, Some(Command::Run { .. }));
            #[cfg(unix)]
            let mobile_relay = matches!(
                &args.command,
                Some(Command::ApiBridge {
                    require_serverless_context: true,
                    ..
                })
            );
            #[cfg(not(unix))]
            let mobile_relay = false;
            let mobile_relay = mobile_relay
                || (headless
                    && optional_env("JCODE_SERVERLESS_VAULT_READ_ONLY").as_deref() == Some("1"));
            if !mobile_relay && crate::subscription_catalog::configured_api_key().is_none() {
                anyhow::bail!(
                    "No Jcode account token found. Sign in with `jcode login jcode` or set JCODE_API_KEY."
                );
            }
            // Until the exchange identifies the tenant, keep a private address
            // for offline fallback. Bridges and headless runs stay private.
            let pool = !args.has_socket_override()
                && matches!(args.command, None | Some(Command::SelfDev { build: false }));
            let pool_selfdev = pool
                && (super::selfdev::client_selfdev_requested()
                    || args.command.is_some()
                    || (!args.no_selfdev
                        && crate::build::is_jcode_repo(&std::env::current_dir()?)));
            if !args.has_socket_override() {
                server::use_per_run_socket();
            }
            let announce = args.command.is_some();
            let provider = args.provider;
            let model = args.model.clone();
            let profile = args.provider_profile.clone();
            let url = url.to_owned();
            let interactive_background_boot = pool;
            let startup = async move {
                let started = std::time::Instant::now();
                let attempt = || async {
                    tokio::time::timeout(SERVERLESS_EXCHANGE_TIMEOUT, async {
                        let provider = provider.as_arg_value();
                        if mobile_relay {
                            crate::serverless_client::bootstrap_mobile_relay(&url, provider).await
                        } else {
                            crate::serverless_client::bootstrap_serverless_tui_env(&url, provider)
                                .await
                        }
                    })
                    .await
                    .map_err(|_| anyhow::anyhow!("timed out reaching {url}"))
                    .and_then(|result| result)
                    .context("serverless grant exchange failed")
                };
                let deadline = started + SERVERLESS_EXCHANGE_NETWORK_WAIT;
                let mut exchange = attempt().await;
                while let Err(error) = &exchange {
                    if !serverless_exchange_network_error(error)
                        || std::time::Instant::now() >= deadline
                    {
                        break;
                    }
                    crate::logging::warn(&format!(
                        "serverless exchange hit a network error, waiting for connectivity: {error:#}"
                    ));
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    let wait = async {
                        if crate::network_retry::is_probably_online().await {
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        } else {
                            crate::network_retry::wait_until_probably_online().await;
                        }
                    };
                    if tokio::time::timeout(remaining, wait).await.is_err() {
                        break;
                    }
                    exchange = match tokio::time::timeout_at(
                        tokio::time::Instant::from_std(deadline),
                        attempt(),
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(_) => break,
                    };
                }
                if let Err(error) = exchange {
                    if !interactive_background_boot {
                        return Err(error);
                    }
                    crate::logging::warn(&format!(
                        "serverless unavailable, falling back to local runtime: {error:#}"
                    ));
                    crate::serverless_client::clear_serverless_env();
                    crate::env::remove_var("JCODE_MOBILE_GRANT_B64");
                    crate::env::set_var(
                        "JCODE_SERVERLESS_FALLBACK_NOTICE",
                        if serverless_exchange_network_error(&error) {
                            "⚠ Could not reach Jcode serverless (network unavailable). This session is running locally."
                        } else {
                            "⚠ Jcode serverless is unavailable right now. This session is running locally."
                        },
                    );
                    spawn_owned_server_with_announce(
                        &provider,
                        model.as_deref(),
                        profile.as_deref(),
                        false,
                    )
                    .await
                    .context("local fallback server failed to start")?;
                    return Ok(());
                }
                if pool {
                    if pool_selfdev {
                        crate::env::set_var("JCODE_DEBUG_CONTROL", "1");
                    }
                    // The TUI confirms --model on the actual session fork,
                    // which may have a different saved route on resume.
                    crate::serverless_client::daemon_pool::select(provider.as_arg_value())?;
                    super::server_lifecycle::spawn_server_with_lifetime(
                        &provider,
                        None,
                        profile.as_deref(),
                        None,
                        super::server_lifecycle::ServerLifetime::ServerlessPool,
                        false,
                    )
                    .await
                    .context("shared serverless daemon failed to start")?;
                } else if !headless {
                    spawn_owned_server_with_announce(
                        &provider,
                        model.as_deref(),
                        profile.as_deref(),
                        announce,
                    )
                    .await
                    .context("serverless server failed to start")?;
                }
                Ok(())
            };
            if !interactive_background_boot {
                await_serverless_startup(startup).await?;
            } else {
                crate::startup_profile::mark("serverless_exchange_spawned");
                crate::server_spawn::BACKGROUND_STARTUP.begin();
                let startup = Box::pin(startup);
                tokio::spawn(async move {
                    let result = super::server_lifecycle::terminal_startup(pool, startup).await;
                    if let Err(error) = &result {
                        crate::logging::warn(&format!("serverless startup failed: {error:#}"));
                    }
                    crate::server_spawn::BACKGROUND_STARTUP.finish(result);
                });
                return Ok(true);
            }
        }
    }
    Ok(false)
}
