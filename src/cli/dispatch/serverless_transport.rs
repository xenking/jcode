use super::{ProviderChoice, ServerlessTarget, ensure_serverless_runtime_tunnel, optional_env};
use crate::server;
use anyhow::{Context, Result};

pub(super) fn serverless_default_enabled(has_cli_url: bool) -> bool {
    match optional_env("JCODE_SERVERLESS")
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("0" | "false" | "no" | "off") => false,
        Some("1" | "true" | "yes" | "on") => true,
        // The fork ships no default gateway, so a bare TUI must keep using the daemon.
        _ => {
            has_cli_url
                || optional_env(crate::serverless_client::SERVERLESS_URL_ENV)
                    .is_some_and(|url| !url.trim().is_empty())
                || crate::config::Config::load()
                    .features
                    .serverless
                    .unwrap_or(false)
        }
    }
}

pub(super) async fn prepare_serverless_transport(
    target: ServerlessTarget<'_>,
    provider: &ProviderChoice,
) -> Result<()> {
    if optional_env("JCODE_SERVERLESS_RUNTIME").is_none() {
        crate::env::set_var("JCODE_SERVERLESS_RUNTIME", "serverless");
    }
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
            let socket =
                std::env::temp_dir().join(format!("jcode-serverless-{}.sock", std::process::id()));
            let socket = socket
                .to_str()
                .context("Serverless socket path is not UTF-8")?;
            crate::serverless_client::bootstrap_serverless_tui_env(url, provider.as_arg_value())
                .await?;
            server::set_socket_path(socket);
        }
    }
    Ok(())
}
