use super::{
    Args, Command, SERVERLESS_SERVER_PENDING, ServerlessTarget, await_serverless_startup,
    ensure_serverless_runtime_tunnel, optional_env,
    server_lifecycle::spawn_owned_server_with_announce,
};
use crate::server;
use anyhow::{Context, Result};
use std::sync::atomic::Ordering;
use std::time::Duration;

/// How long an interactive launch waits on the gateway before falling back to
/// a local runtime. Kept well under the overall startup timeout.
const SERVERLESS_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(8);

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

pub(super) async fn prepare_serverless_transport(
    target: ServerlessTarget<'_>,
    args: &Args,
) -> Result<()> {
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
            if !args.has_socket_override() {
                server::use_per_run_socket();
            }
            let announce = args.command.is_some();
            let provider = args.provider;
            let model = args.model.clone();
            let profile = args.provider_profile.clone();
            let url = url.to_owned();
            let interactive_background_boot = args.command.is_none();
            let startup = async move {
                let exchange = tokio::time::timeout(SERVERLESS_EXCHANGE_TIMEOUT, async {
                    let provider = provider.as_arg_value();
                    if mobile_relay {
                        crate::serverless_client::bootstrap_mobile_relay(&url, provider).await
                    } else {
                        crate::serverless_client::bootstrap_serverless_tui_env(&url, provider).await
                    }
                })
                .await
                .map_err(|_| anyhow::anyhow!("timed out reaching {url}"))
                .and_then(|result| result)
                .context("serverless grant exchange failed");
                if let Err(error) = exchange {
                    if !interactive_background_boot {
                        return Err(error);
                    }
                    // Offline or gateway unreachable: keep the session usable
                    // by falling back to a plain local runtime on the same
                    // per-run socket instead of leaving the TUI with no server.
                    crate::logging::warn(&format!(
                        "serverless unavailable, falling back to local runtime: {error:#}"
                    ));
                    crate::serverless_client::clear_serverless_env();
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
                if !headless {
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
            if args.command.is_some() {
                await_serverless_startup(startup).await?;
            } else {
                SERVERLESS_SERVER_PENDING.store(true, Ordering::SeqCst);
                crate::startup_profile::mark("serverless_exchange_spawned");
                crate::server_spawn::BACKGROUND_STARTUP.begin();
                tokio::spawn(async move {
                    let result = await_serverless_startup(startup).await;
                    if let Err(error) = &result {
                        crate::logging::warn(&format!("serverless startup failed: {error:#}"));
                    }
                    crate::server_spawn::BACKGROUND_STARTUP.finish(result);
                });
            }
        }
    }
    Ok(())
}
