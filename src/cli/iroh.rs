use std::{fs::OpenOptions, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use futures::future::BoxFuture;
use iroh::{
    Endpoint, EndpointAddr, EndpointId,
    endpoint::{Connection, QuicTransportConfig, presets},
};
use iroh_tickets::endpoint::EndpointTicket;
use jcode_harness_api_server::{RemoteAccess, run_remote_bridge_stream};
use jcode_sdk::{ConnectOptions, IROH_HARNESS_ALPN, IrohIdentity, JcodeClient};
use tokio::{sync::watch, task::JoinSet};

mod peers;
mod policy;
use peers::{PeerAllowlist, PeerRole};
use policy::Policy;

#[cfg(all(test, unix))]
mod tests;

#[derive(clap::Subcommand, Debug)]
pub(crate) enum Command {
    /// Print this machine's public endpoint ID and ticket
    Identity,
    /// Allow a remote endpoint ID to use this daemon. A running daemon applies it
    Allow {
        endpoint_id: EndpointId,
        label: String,
        /// `owner-device` gets the full Harness API, `daemon` only lists published sessions
        #[arg(long, value_enum, default_value_t = PeerRole::OwnerDevice)]
        role: PeerRole,
    },
    /// Remove an endpoint ID and close its live connections
    Revoke { endpoint_id: EndpointId },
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
        Command::Allow {
            endpoint_id,
            label,
            role,
        } => {
            PeerAllowlist::allow(&peers_dir()?, endpoint_id, &label, role)?;
            println!(
                "Allowed {endpoint_id} as {role}. A running jcode serve applies it within a second."
            );
        }
        Command::Revoke { endpoint_id } => {
            if PeerAllowlist::revoke(&peers_dir()?, endpoint_id)? {
                println!("Revoked {endpoint_id}. Its live connections close within a second.");
            } else {
                println!("{endpoint_id} was not allowed.");
            }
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

fn peers_dir() -> Result<PathBuf> {
    Ok(crate::storage::jcode_dir()?.join("iroh"))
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
        let policy = Arc::new(Policy::load(&dir)?);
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
        tokio::join!(listen(&endpoint, policy, socket), async {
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

/// Accept peers and follow allowlist changes until the endpoint closes.
async fn listen(endpoint: &Endpoint, policy: Arc<Policy>, socket: PathBuf) {
    tokio::select! {
        () = accept(endpoint, Arc::clone(&policy), socket) => {}
        () = policy.follow() => {}
    }
}

async fn accept(endpoint: &Endpoint, policy: Arc<Policy>, socket: PathBuf) {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            Some(_) = clients.join_next(), if !clients.is_empty() => {}
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                let policy = Arc::clone(&policy);
                let socket = socket.clone();
                clients.spawn(async move {
                    let Ok(connection) = incoming.await else { return };
                    // Read the files now so a key revoked a moment ago is
                    // refused even before the next timed reload.
                    policy.reload();
                    let mut peers = policy.peers();
                    let Some(role) = peers.borrow_and_update().role(connection.remote_id()) else {
                        connection.close(1u32.into(), b"peer not allowed");
                        return;
                    };
                    serve_peer(connection, role, peers, &policy, socket).await;
                });
            }
        }
    }
}

/// Serve one connection while its key keeps the role it was admitted with.
async fn serve_peer(
    connection: Connection,
    role: PeerRole,
    mut peers: watch::Receiver<Arc<PeerAllowlist>>,
    policy: &Policy,
    socket: PathBuf,
) {
    let id = connection.remote_id();
    let mut streams = JoinSet::new();
    loop {
        tokio::select! {
            Some(_) = streams.join_next(), if !streams.is_empty() => {}
            changed = peers.changed() => {
                if changed.is_err() || peers.borrow_and_update().role(id) != Some(role) {
                    connection.close(2u32.into(), b"peer access changed");
                    break;
                }
            }
            stream = connection.accept_bi() => {
                let Ok((send, recv)) = stream else { break };
                let access = match role {
                    PeerRole::OwnerDevice => RemoteAccess::Full,
                    PeerRole::Daemon => RemoteAccess::Inspect(policy.published()),
                };
                let socket = socket.clone();
                streams.spawn(async move {
                    if let Err(error) = run_remote_bridge_stream(recv, send, socket, access).await {
                        crate::logging::debug(&format!("iroh Harness stream ended: {error:#}"));
                    }
                });
            }
        }
    }
}
