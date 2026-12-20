use std::{fs::OpenOptions, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use futures::FutureExt;
use futures::future::BoxFuture;
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl,
    endpoint::{Builder, Connection, QuicTransportConfig, RecvStream, SendStream, presets},
};
use iroh_tickets::endpoint::EndpointTicket;
use jcode_harness_api_server::{RemoteAccess, run_remote_bridge_stream};
use jcode_sdk::{ConnectOptions, IROH_HARNESS_ALPN, IrohIdentity, JcodeClient};
use tokio::{sync::watch, task::JoinSet};

use crate::config::IrohRelays;
use crate::server::harness_listener::federation::{
    Federation, Link, Links, RemoteAddress,
    wire::{FEDERATION_ALPN, blob, governance::ALPN as GOVERNANCE_ALPN},
};

mod blobs;
mod federation;
use federation::Inbound;
mod frames;
mod governance;
mod offers;
mod peers;
mod policy;
mod proxy;
mod rig_skill_grants;
use peers::{PeerAllowlist, PeerRole};
use policy::Policy;

#[cfg(all(test, unix))]
mod proxy_tests;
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
    /// Pair a local session with a session on another daemon for direct messages.
    /// The other daemon's owner links the same pair the other way round
    Link {
        /// Session ID on this machine
        local_session: String,
        /// How this machine names the remote session, such as fox@ai-core
        address: String,
        /// The remote daemon's endpoint ID, allowed here with `--role daemon`
        endpoint_id: EndpointId,
        /// Session ID on the remote daemon
        remote_session: String,
    },
    /// Remove a pairing made with `link`
    Unlink {
        local_session: String,
        address: String,
    },
    /// Allow a peer daemon to start workers on this daemon, optionally only
    /// inside these workspace roots. Applies without a restart
    Enroll {
        endpoint_id: EndpointId,
        #[arg(long = "root")]
        roots: Vec<PathBuf>,
    },
    /// Remove a peer daemon's permission to start workers here
    Unenroll { endpoint_id: EndpointId },
    /// Connect to a daemon by ticket or endpoint ID and check its Harness API
    Ping { target: String },
    /// Serve a remote daemon's Harness API on a loopback WebSocket
    Proxy {
        /// Remote daemon ticket or endpoint ID
        target: String,
        /// Loopback listen address, for example 127.0.0.1:45789
        #[arg(long)]
        listen: String,
        /// Where to write the local bearer token (mode 0600)
        #[arg(long = "token-file")]
        token_file: Option<PathBuf>,
    },
    #[cfg(debug_assertions)]
    #[command(hide = true)]
    BudgetTest { input: String },
    #[cfg(debug_assertions)]
    #[command(hide = true)]
    ApprovalTest { input: String },
    /// Enroll a scoped service for governance, never owner or daemon access.
    Governance(governance::EnrollArgs),
    /// Show what a peer can run and, with --model, what this machine resolves
    Offers(offers::OffersArgs),
}

pub(super) async fn run(command: Command) -> Result<()> {
    match command {
        #[cfg(debug_assertions)]
        Command::BudgetTest { input } => println!(
            "{}",
            crate::server::harness_listener::federation::budget_test(&input)?
        ),
        #[cfg(debug_assertions)]
        Command::ApprovalTest { input } => println!(
            "{}",
            crate::server::harness_listener::federation::approval_test(&input)?
        ),
        Command::Identity => {
            let identity = IrohIdentity::load_or_create(&crate::storage::jcode_dir()?)?;
            let id = identity.endpoint_id();
            let relays = parsed_relays(&crate::config::config().iroh.relay_urls)?;
            let mut address = EndpointAddr::new(id);
            for relay in &relays {
                address = address.with_relay_url(relay.clone());
            }
            println!("Endpoint ID: {id}");
            if relays.is_empty() {
                println!("Relays: iroh public relays");
            } else {
                let names = relays
                    .iter()
                    .map(|relay| relay.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                println!("Relays: {names}");
            }
            println!("Ticket: {}", EndpointTicket::new(address));
        }
        Command::Allow {
            endpoint_id,
            label,
            role,
        } => {
            anyhow::ensure!(
                role != PeerRole::Governance,
                "use 'jcode iroh governance' to set the service and mission scopes"
            );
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
        Command::Link {
            local_session,
            address,
            endpoint_id,
            remote_session,
        } => {
            let address: RemoteAddress = address.parse()?;
            Links::link(
                &Links::path()?,
                Link {
                    local: local_session.parse()?,
                    address: address.clone(),
                    daemon: federation::daemon_id(endpoint_id),
                    remote: remote_session.parse()?,
                },
            )?;
            println!("Linked {local_session} with {address}.");
        }
        Command::Unlink {
            local_session,
            address,
        } => {
            let address: RemoteAddress = address.parse()?;
            if Links::unlink(&Links::path()?, &local_session.parse()?, &address)? {
                println!("Unlinked {local_session} from {address}.");
            } else {
                println!("{local_session} was not linked with {address}.");
            }
        }
        Command::Enroll { endpoint_id, roots } => {
            let home = crate::storage::jcode_dir()?;
            let peer = federation::daemon_id(endpoint_id);
            crate::server::harness_listener::federation::spawn::enroll(&home, peer, &roots)?;
            println!("Enrolled {endpoint_id} for remote spawn on this daemon.");
        }
        Command::Unenroll { endpoint_id } => {
            let home = crate::storage::jcode_dir()?;
            let peer = federation::daemon_id(endpoint_id);
            if crate::server::harness_listener::federation::spawn::unenroll(&home, peer)? {
                println!("Unenrolled {endpoint_id} from remote spawn.");
            } else {
                println!("{endpoint_id} was not enrolled.");
            }
        }
        Command::Ping { target } => {
            let relays = parsed_relays(&crate::config::config().iroh.relay_urls)?;
            tokio::task::spawn_blocking(move || {
                let client = JcodeClient::connect_iroh_with_relays(
                    &target,
                    ConnectOptions {
                        client_name: "jcode-iroh-cli".into(),
                        request_timeout: Some(Duration::from_secs(10)),
                        ..Default::default()
                    },
                    relays,
                )?;
                client.ping()
            })
            .await??;
            println!("pong");
        }
        Command::Proxy {
            target,
            listen,
            token_file,
        } => proxy::run(target, listen, token_file).await?,
        Command::Governance(args) => governance::enroll(args)?,
        Command::Offers(args) => offers::run(args).await?,
    }
    Ok(())
}

fn peers_dir() -> Result<PathBuf> {
    Ok(crate::storage::jcode_dir()?.join("iroh"))
}

/// Parse the validated config strings into iroh's relay URLs at this boundary.
fn parsed_relays(relays: &IrohRelays) -> Result<Vec<RelayUrl>> {
    relays
        .iter()
        .map(|relay| {
            relay
                .as_str()
                .parse::<RelayUrl>()
                .with_context(|| format!("iroh.relay_urls: {relay}"))
        })
        .collect()
}

/// Endpoint options derived from `[iroh] relay_urls` and `relay_only`.
#[derive(Debug, PartialEq)]
struct EndpointOptions {
    /// Relays that replace iroh's public ones. `None` keeps the preset's.
    custom_relays: Option<Vec<RelayUrl>>,
    relay_only: bool,
}

impl EndpointOptions {
    fn from_config(relays: &IrohRelays, relay_only: bool) -> Result<Self> {
        let parsed = parsed_relays(relays)?;
        Ok(Self {
            custom_relays: (!parsed.is_empty()).then_some(parsed),
            relay_only,
        })
    }

    fn relay_mode(&self) -> Option<RelayMode> {
        self.custom_relays
            .as_ref()
            .map(|relays| RelayMode::custom(relays.clone()))
    }

    fn apply(self, mut builder: Builder) -> Builder {
        if self.relay_only {
            builder = builder.clear_ip_transports();
        }
        if let Some(mode) = self.relay_mode() {
            builder = builder.relay_mode(mode);
        }
        builder
    }
}

pub(super) fn serve(
    socket: PathBuf,
    federation: Arc<Federation>,
) -> BoxFuture<'static, Result<()>> {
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
        let iroh = &crate::config::config().iroh;
        let options = EndpointOptions::from_config(&iroh.relay_urls, iroh.relay_only)?;
        let builder = options.apply(Endpoint::builder(presets::N0));
        let endpoint = builder
            .secret_key(identity.into_secret_key())
            .alpns(vec![
                IROH_HARNESS_ALPN.to_vec(),
                FEDERATION_ALPN.to_vec(),
                blob::ALPN.to_vec(),
                GOVERNANCE_ALPN.to_vec(),
            ])
            .transport_config(
                QuicTransportConfig::builder()
                    .max_idle_timeout(Some(Duration::from_secs(10).try_into()?))
                    .build(),
            )
            .bind()
            .await
            .context("bind iroh endpoint")?;
        federation.set_self_daemon(federation::daemon_id(endpoint.id()));
        let published = async {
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
        };
        let pool = Arc::new(federation::Pool::default());
        let serve = async {
            tokio::select! {
                () = listen(&endpoint, Arc::clone(&policy), socket, Arc::clone(&federation), Arc::clone(&pool)) => {}
                () = federation::carry_outgoing(endpoint.clone(), policy, federation, pool) => {}
            }
        };
        tokio::join!(serve, published);
        Ok(())
    })
}

/// Accept peers and follow allowlist changes until the endpoint closes.
async fn listen<F: Inbound>(
    endpoint: &Endpoint,
    policy: Arc<Policy>,
    socket: PathBuf,
    federation: Arc<F>,
    pool: Arc<federation::Pool>,
) {
    tokio::select! {
        () = accept(endpoint, Arc::clone(&policy), socket, federation, pool) => {}
        () = policy.follow() => {}
    }
}

async fn accept<F: Inbound>(
    endpoint: &Endpoint,
    policy: Arc<Policy>,
    socket: PathBuf,
    federation: Arc<F>,
    pool: Arc<federation::Pool>,
) {
    let mut clients = JoinSet::new();
    let relay_pacer = Arc::new(blobs::RelayPacer::new(
        crate::config::config().iroh.relay_blob_kib_per_sec,
    ));
    loop {
        tokio::select! {
            Some(_) = clients.join_next(), if !clients.is_empty() => {}
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                let policy = Arc::clone(&policy);
                let socket = socket.clone();
                let federation = Arc::clone(&federation);
                let endpoint = endpoint.clone();
                let relay_pacer = Arc::clone(&relay_pacer);
                let pool = Arc::clone(&pool);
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
                    if connection.alpn() == GOVERNANCE_ALPN {
                        governance::accept(connection, role, peers, federation.governance()).await;
                        return;
                    }
                    if role == PeerRole::Governance {
                        connection.close(3u32.into(), b"governance key needs governance ALPN");
                        return;
                    }
                    if matches!(connection.alpn(), FEDERATION_ALPN | blob::ALPN) {
                        if role != PeerRole::Daemon {
                            connection.close(3u32.into(), b"federation needs the daemon role");
                            return;
                        }
                        let peer = federation::daemon_id(connection.remote_id());
                        if connection.alpn() == blob::ALPN {
                            let Some(store) = federation.blob_store() else {
                                connection.close(3u32.into(), b"blobs not available");
                                return;
                            };
                            let connection_for_streams = connection.clone();
                            serve_peer(connection, role, peers, |send, recv| {
                                blobs::serve(peer, Arc::clone(&store), connection_for_streams.clone(), Arc::clone(&relay_pacer), send, recv)
                                    .boxed()
                            }).await;
                            return;
                        }
                        let pool = Arc::clone(&pool);
                        let connection_for_streams = connection.clone();
                        serve_peer(connection, role, peers, move |send, recv| {
                            federation::serve_stream(peer, Arc::clone(&federation), endpoint.clone(), Arc::clone(&pool), connection_for_streams.clone(), send, recv)
                                .map(|result| {
                                    if let Err(error) = result {
                                        crate::logging::debug(&format!(
                                            "iroh federation stream ended: {error:#}"
                                        ));
                                    }
                                })
                                .boxed()
                        })
                        .await;
                        return;
                    }
                    let peer_id = connection.remote_id();
                    serve_peer(connection, role, peers, |send, recv| {
                        let access = match role {
                            PeerRole::OwnerDevice => RemoteAccess::Full {
                                rig_skills: rig_skill_grants::access(policy.dir(), peer_id),
                            },
                            PeerRole::Daemon => RemoteAccess::Inspect(policy.published()),
                            PeerRole::Governance => unreachable!("governance peers were refused before stream acceptance"),
                        };
                        run_remote_bridge_stream(recv, send, socket.clone(), access)
                            .map(|result| {
                                if let Err(error) = result {
                                    crate::logging::debug(&format!(
                                        "iroh Harness stream ended: {error:#}"
                                    ));
                                }
                            })
                            .boxed()
                    })
                    .await;
                });
            }
        }
    }
}

/// Serve one connection's streams while its key keeps the role it was
/// admitted with.
async fn serve_peer(
    connection: Connection,
    role: PeerRole,
    mut peers: watch::Receiver<Arc<PeerAllowlist>>,
    serve_stream: impl Fn(SendStream, RecvStream) -> BoxFuture<'static, ()>,
) {
    let id = connection.remote_id();
    crate::logging::info(&format!(
        "iroh connection from {id} role={role} path={}",
        selected_path(&connection)
    ));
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
                streams.spawn(serve_stream(send, recv));
            }
        }
    }
}

fn selected_path(connection: &Connection) -> String {
    connection
        .paths()
        .iter()
        .find(|path| path.is_selected())
        .map(|path| format!("{:?}", path.remote_addr()))
        .unwrap_or_else(|| "none".into())
}
