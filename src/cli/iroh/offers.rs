//! `jcode iroh offers <peer>`: print what a peer daemon can run, and with
//! `--model` show (and have the peer confirm) what this machine would resolve.

use anyhow::{Context, Result, anyhow, bail};
use iroh::{Endpoint, EndpointAddr, EndpointId, endpoint::presets};
use jcode_sdk::IrohIdentity;
use std::time::Instant;

use super::frames::{read_frame, write_frame};
use crate::config::config;
use crate::server::harness_listener::federation::{
    offers::{GrantConstraints, OwnerPolicy, PlacementInput, PlacementRequest, resolve_placement},
    wire::{
        self, FEDERATION_ALPN, Hello, Reply, Request,
        offers::{
            OfferTable, PlacementCause, PlacementRefusal, ResolveReply, ResolveRequest,
            ResolvedPlacement, RouteOffer,
        },
    },
};

#[derive(clap::Args, Debug)]
pub(crate) struct OffersArgs {
    /// Peer daemon ticket or endpoint ID
    peer: String,
    /// Model or canonical provider:model to resolve
    #[arg(long)]
    model: Option<String>,
    /// Requested reasoning effort
    #[arg(long)]
    effort: Option<String>,
    /// Tool the worker cannot run without; a missing one refuses. Repeatable.
    #[arg(long = "require-tool")]
    require_tools: Vec<String>,
    /// Preferred tool; a dropped one is reported. Repeatable.
    #[arg(long = "optional-tool")]
    optional_tools: Vec<String>,
    /// Asking seat on this machine; its saved grant bounds the placement
    #[arg(long)]
    seat: Option<String>,
    /// Write the fetched offer table as JSON to this path
    #[arg(long = "dump-table")]
    dump_table: Option<std::path::PathBuf>,
    /// Resolve against a saved offer table instead of the freshly fetched one
    #[arg(long = "table")]
    table: Option<std::path::PathBuf>,
    /// Print request timing on the last line
    #[arg(long)]
    timing: bool,
}

#[derive(Default)]
struct Timings {
    bind_us: u128,
    connect_us: u128,
    hello_us: u128,
    describe_us: u128,
    resolve_us: u128,
}

pub(super) async fn run(args: OffersArgs) -> Result<()> {
    let begin = Instant::now();
    let home = crate::storage::jcode_dir()?;
    let identity = IrohIdentity::load_or_create(&home)?;
    let address = parse_target(&args.peer)?;
    let endpoint = Endpoint::builder(presets::N0)
        .secret_key(identity.into_secret_key())
        .alpns(vec![FEDERATION_ALPN.to_vec()])
        .bind()
        .await
        .context("bind iroh endpoint")?;
    let mut timings = Timings {
        bind_us: begin.elapsed().as_micros(),
        ..Timings::default()
    };
    let connect_started = Instant::now();
    let connection = endpoint
        .connect(address, FEDERATION_ALPN)
        .await
        .with_context(|| format!("connect to daemon {}", args.peer))?;
    timings.connect_us = connect_started.elapsed().as_micros();
    let result = run_connected(&connection, &args, &mut timings).await;
    endpoint.close().await;
    if args.timing {
        println!(
            "TIMING bind_us={} connect_us={} hello_us={} describe_us={} resolve_us={} total_us={}",
            timings.bind_us,
            timings.connect_us,
            timings.hello_us,
            timings.describe_us,
            timings.resolve_us,
            begin.elapsed().as_micros()
        );
    }
    result
}

fn parse_target(target: &str) -> Result<EndpointAddr> {
    match target.parse::<EndpointId>() {
        Ok(id) => Ok(EndpointAddr::new(id)),
        Err(_) => target
            .parse::<iroh_tickets::endpoint::EndpointTicket>()
            .map(EndpointAddr::from)
            .map_err(|error| anyhow!("expected an iroh ticket or endpoint ID: {error}")),
    }
}

async fn run_connected(
    connection: &iroh::endpoint::Connection,
    args: &OffersArgs,
    timings: &mut Timings,
) -> Result<()> {
    let hello_started = Instant::now();
    handshake(connection).await?;
    timings.hello_us = hello_started.elapsed().as_micros();
    let describe_started = Instant::now();
    let fetched = describe(connection).await?;
    timings.describe_us = describe_started.elapsed().as_micros();
    if let Some(path) = &args.dump_table {
        std::fs::write(path, serde_json::to_vec_pretty(&fetched)?)
            .with_context(|| format!("write offer table {}", path.display()))?;
        println!("Saved offer table to {}", path.display());
    }
    let table = match &args.table {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("read offer table {}", path.display()))?;
            let saved = serde_json::from_str::<OfferTable>(&text)
                .with_context(|| format!("parse offer table {}", path.display()))?;
            println!("Using saved offer table from {}", path.display());
            print_table(&args.peer, &saved);
            saved
        }
        None => {
            print_table(&args.peer, &fetched);
            fetched
        }
    };

    let Some(model) = args.model.as_deref() else {
        return Ok(());
    };

    let owner = OwnerPolicy::from_config().map_err(|error| anyhow!("{error}"))?;
    let grant = match args.seat.as_deref() {
        Some(seat) => match crate::session::Session::load_startup_stub(seat)
            .with_context(|| format!("load seat {seat}"))
            .and_then(|session| match session.spawn_grant() {
                Some(grant) => GrantConstraints::from_grant(grant),
                None => Ok(GrantConstraints::open()),
            }) {
            Ok(grant) => grant,
            Err(error) => bail!("{error:#}"),
        },
        None => GrantConstraints::open(),
    };
    let request = PlacementRequest {
        model: Some(model.to_owned()),
        effort: args.effort.clone(),
        required_tools: args.require_tools.clone(),
        optional_tools: args.optional_tools.clone(),
    };
    let mut table = table;
    for attempt in 0..2 {
        let resolve_started = Instant::now();
        let placement = match resolve_placement(PlacementInput {
            agents: &config().agents,
            owner: &owner,
            grant: &grant,
            offers: &table,
            request: &request,
        }) {
            Ok(placement) => placement,
            Err(refusal) => {
                timings.resolve_us = resolve_started.elapsed().as_micros();
                print_refusal(&refusal);
                return Ok(());
            }
        };
        print_placement(&placement);
        let reply = exchange(
            connection,
            &Request::Resolve(Box::new(ResolveRequest {
                placement: placement.clone(),
            })),
        )
        .await?;
        timings.resolve_us = resolve_started.elapsed().as_micros();
        match reply {
            Reply::Resolve(reply) => match *reply {
                ResolveReply::Confirmed { placement } => {
                    println!(
                        "Resolve: confirmed by {} at revision {} (route_id {})",
                        args.peer, placement.offer_revision.0, placement.route_id
                    );
                    return Ok(());
                }
                ResolveReply::Refused { refusal } => {
                    println!(
                        "Resolve: refused by {}: {}",
                        args.peer,
                        cause_name(refusal.cause)
                    );
                    println!("  {}", refusal.detail);
                    if refusal.cause == PlacementCause::OfferRevisionStale && attempt == 0 {
                        println!("Refetching offers and resolving again.");
                        table = describe(connection).await?;
                        print_table(&args.peer, &table);
                        continue;
                    }
                    return Ok(());
                }
            },
            other => bail!("peer answered Resolve with {other:?}"),
        }
    }
    Ok(())
}

async fn handshake(connection: &iroh::endpoint::Connection) -> Result<u16> {
    let ours = Hello::new(0);
    let reply = exchange(connection, &Request::Hello(ours.clone())).await?;
    let Reply::Hello(theirs) = reply else {
        bail!("peer answered hello with {reply:?}");
    };
    let minor = ours.common_minor(&theirs).with_context(|| {
        format!(
            "peer speaks federation minor {:?}, this build {:?}",
            theirs.minor, ours.minor
        )
    })?;
    if minor < wire::offers::MINOR {
        bail!(
            "peer speaks federation minor {minor}; route offers need minor {}",
            wire::offers::MINOR
        );
    }
    Ok(minor)
}

async fn describe(connection: &iroh::endpoint::Connection) -> Result<OfferTable> {
    match exchange(connection, &Request::DescribeOffers).await? {
        Reply::Offers(table) => Ok(*table),
        Reply::Refused(refusal) => bail!("peer refused DescribeOffers: {}", refusal.detail),
        other => bail!("peer answered DescribeOffers with {other:?}"),
    }
}

async fn exchange(connection: &iroh::endpoint::Connection, request: &Request) -> Result<Reply> {
    let (mut send, mut recv) = connection.open_bi().await?;
    write_frame(&mut send, request).await?;
    send.finish()?;
    read_frame(&mut recv).await
}

fn print_table(peer: &str, table: &OfferTable) {
    println!("Peer: {peer}");
    println!("Offer revision: {}", table.revision().0);
    println!("Offers: {}", table.offers().len());
    for offer in table.offers() {
        print_offer(offer);
    }
    println!(
        "Tools: {} (manifest {})",
        table.tools().entries().len(),
        table.tools().digest()
    );
    let names: Vec<&str> = table
        .tools()
        .entries()
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    println!(
        "  {}",
        if names.is_empty() {
            "(none)".to_owned()
        } else {
            names.join(", ")
        }
    );
}

fn print_offer(offer: &RouteOffer) {
    let efforts = if offer.efforts.is_empty() {
        "none".to_owned()
    } else {
        offer.efforts.join(", ")
    };
    let prices = match offer.prices {
        Some(prices) => format!(
            "input={} output={} micros/Mtok",
            prices
                .input_per_mtok_micros
                .map_or_else(|| "?".into(), |value| value.to_string()),
            prices
                .output_per_mtok_micros
                .map_or_else(|| "?".into(), |value| value.to_string()),
        ),
        None => "unknown".to_owned(),
    };
    let budget = if offer.api_method.starts_with("openai-compatible:") {
        "metered"
    } else {
        "not metered by the budget"
    };
    println!("  route {}", offer.route);
    println!("    api_method: {}", offer.api_method);
    println!("    efforts: {efforts}");
    println!("    prices: {prices}");
    println!("    route_id: {}", offer.route_id);
    println!("    budget: {budget}");
}

fn print_placement(placement: &ResolvedPlacement) {
    println!("Placement:");
    println!("  route: {}", placement.route);
    println!("  api_method: {}", placement.api_method);
    println!("  route_id: {}", placement.route_id);
    println!(
        "  effort: {}",
        placement.effort.as_deref().unwrap_or("(none)")
    );
    println!(
        "  tools: {}",
        if placement.tools.is_empty() {
            "(none)".to_owned()
        } else {
            placement.tools.join(", ")
        }
    );
    if !placement.dropped_optional_tools.is_empty() {
        println!(
            "  dropped optional tools: {}",
            placement.dropped_optional_tools.join(", ")
        );
    }
    println!("  offer revision: {}", placement.offer_revision.0);
    println!("  manifest digest: {}", placement.manifest_digest);
}

fn print_refusal(refusal: &PlacementRefusal) {
    println!("Refused: {}", cause_name(refusal.cause));
    println!("  {}", refusal.detail);
    if !refusal.missing_tools.is_empty() {
        println!("  missing tools: {}", refusal.missing_tools.join(", "));
    }
    let offered: Vec<String> = refusal
        .available
        .offered
        .iter()
        .map(ToString::to_string)
        .collect();
    println!(
        "  peer offers: {}",
        if offered.is_empty() {
            "(none)".to_owned()
        } else {
            offered.join(", ")
        }
    );
    if !refusal.available.owner_allowlist.is_empty() {
        println!(
            "  owner allowlist: {}",
            refusal
                .available
                .owner_allowlist
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if !refusal.available.grant_allowlists.is_empty() {
        let lists: Vec<String> = refusal
            .available
            .grant_allowlists
            .iter()
            .map(|list| {
                list.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        println!("  grant allowlists: {}", lists.join("; "));
    }
    if !refusal.available.offered_tools.is_empty() {
        println!(
            "  peer tools: {}",
            refusal.available.offered_tools.join(", ")
        );
    }
}

fn cause_name(cause: PlacementCause) -> &'static str {
    match cause {
        PlacementCause::ModelNotOffered => "model_not_offered",
        PlacementCause::ModelNotAllowedByOwner => "model_not_allowed_by_owner",
        PlacementCause::ModelNotAllowedByGrant => "model_not_allowed_by_grant",
        PlacementCause::TransportNotMetered => "transport_not_metered",
        PlacementCause::GrantEffortCap => "grant_effort_cap",
        PlacementCause::EffortUnsupported => "effort_unsupported",
        PlacementCause::RequiredToolNotPermitted => "required_tool_not_permitted",
        PlacementCause::RequiredToolNotOffered => "required_tool_not_offered",
        PlacementCause::OfferRevisionStale => "offer_revision_stale",
        PlacementCause::RouteWithdrawn => "route_withdrawn",
        PlacementCause::OffersUnavailable => "offers_unavailable",
    }
}
