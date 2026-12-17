use std::{fs::OpenOptions, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use futures::future::BoxFuture;
use iroh::{
    Endpoint, EndpointAddr, EndpointId,
    endpoint::{Connection, QuicTransportConfig, presets},
};
use iroh_tickets::endpoint::EndpointTicket;
use jcode_sdk::{ConnectOptions, IROH_HARNESS_ALPN, IrohIdentity, JcodeClient};
use tokio::task::JoinSet;

mod peers;
use peers::PeerAllowlist;

#[cfg(all(test, unix))]
mod tests;

#[derive(clap::Subcommand, Debug)]
pub(crate) enum Command {
    /// Print this machine's public endpoint ID and ticket
    Identity,
    /// Allow a remote endpoint ID to use this daemon after restart
    Allow {
        endpoint_id: EndpointId,
        label: String,
    },
    /// Connect to a daemon by ticket or endpoint ID and check its Harness API
    Ping { target: String },
}

pub(super) async fn run(command: Command) -> Result<()> {
    match command {
        Command::Identity => {
            let identity = IrohIdentity::load_or_create(&crate::storage::jcode_dir()?)?;
            let id = identity.endpoint_id();
            println!("Endpoint ID: {id}");
            println!("Ticket: {}", EndpointTicket::new(EndpointAddr::new(id)));
        }
        Command::Allow { endpoint_id, label } => {
            PeerAllowlist::allow(
                &crate::storage::jcode_dir()?.join("iroh"),
                endpoint_id,
                &label,
            )?;
            println!("Allowed {endpoint_id}. Restart jcode serve to apply the change.");
        }
        Command::Ping { target } => {
            tokio::task::spawn_blocking(move || {
                let client = JcodeClient::connect_iroh(
                    &target,
                    ConnectOptions {
                        client_name: "jcode-iroh-cli".into(),
                        request_timeout: Some(Duration::from_secs(10)),
                        ..Default::default()
                    },
                )?;
                client.ping()
            })
            .await??;
            println!("pong");
        }
    }
    Ok(())
}

pub(super) fn serve(socket: PathBuf) -> BoxFuture<'static, Result<()>> {
    Box::pin(async move {
        let home = crate::storage::jcode_dir()?;
        let identity = IrohIdentity::load_or_create(&home)?;
        let dir = home.join("iroh");
        let lease = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("listener.lock"))?;
        lease
            .try_lock()
            .context("another daemon owns this iroh listener")?;
        let peers = PeerAllowlist::load(&dir.join("peers"))?;
        let endpoint = Endpoint::builder(presets::N0)
            .secret_key(identity.into_secret_key())
            .alpns(vec![IROH_HARNESS_ALPN.to_vec()])
            .transport_config(
                QuicTransportConfig::builder()
                    .max_idle_timeout(Some(Duration::from_secs(10).try_into()?))
                    .build(),
            )
            .bind()
            .await
            .context("bind iroh endpoint")?;
        tokio::join!(accept(&endpoint, peers, socket), async {
            if let Err(error) =
                tokio::time::timeout(Duration::from_secs(10), endpoint.online()).await
            {
                crate::logging::warn(&format!(
                    "iroh relay was not ready when publishing the Harness ticket: {error}"
                ));
            }
            crate::logging::info(&format!(
                "iroh Harness endpoint {} ticket={}",
                endpoint.id(),
                EndpointTicket::new(endpoint.addr()),
            ));
        });
        Ok(())
    })
}

async fn accept(endpoint: &Endpoint, peers: PeerAllowlist, socket: PathBuf) {
    let peers = Arc::new(peers);
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            Some(_) = clients.join_next(), if !clients.is_empty() => {}
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                let peers = Arc::clone(&peers);
                let socket = socket.clone();
                clients.spawn(async move {
                    let Ok(connection) = incoming.await else { return };
                    if !peers.contains(connection.remote_id()) {
                        connection.close(1u32.into(), b"peer not allowed");
                        return;
                    }
                    serve_peer(connection, socket).await;
                });
            }
        }
    }
}

async fn serve_peer(connection: Connection, socket: PathBuf) {
    let mut streams = JoinSet::new();
    loop {
        tokio::select! {
            Some(_) = streams.join_next(), if !streams.is_empty() => {}
            stream = connection.accept_bi() => {
                let Ok((send, recv)) = stream else { break };
                let socket = socket.clone();
                streams.spawn(async move {
                    if let Err(error) = jcode_harness_api_server::run_remote_bridge_stream(recv, send, socket).await {
                        crate::logging::debug(&format!("iroh Harness stream ended: {error:#}"));
                    }
                });
            }
        }
    }
}
