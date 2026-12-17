use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use anyhow::{Context, Result, anyhow};
use futures::FutureExt;
use iroh::{EndpointId, endpoint::Connection};
use tokio::sync::watch;

use super::{PeerAllowlist, PeerRole, federation::daemon_id, peers_dir, serve_peer};
use crate::server::harness_listener::federation::{
    governance::{self, Credential, Governance},
    wire::governance::MissionKey,
};

#[derive(clap::Args, Debug)]
pub(crate) struct EnrollArgs {
    /// Stable service name. Multiple credentials can belong to one service.
    service: MissionKey,
    #[arg(long)]
    #[cfg_attr(
        unix,
        arg(
            required_unless_present = "local_token_file",
            conflicts_with = "local_token_file"
        )
    )]
    #[cfg_attr(not(unix), arg(required = true))]
    endpoint: Option<EndpointId>,
    /// Read a randomly generated 32-digit lowercase hex token from a mode-0600 file.
    #[cfg(unix)]
    #[arg(long)]
    local_token_file: Option<std::path::PathBuf>,
    /// Exact mission key. Repeat to replace this service's set of scopes.
    #[arg(long = "mission", required = true)]
    missions: Vec<MissionKey>,
    /// Optionally bind a mission to an existing native swarm (MISSION=NATIVE-ID).
    #[arg(long = "bind", value_parser = binding)]
    bindings: Vec<(MissionKey, String)>,
    /// Grant transcript reading for an exact mission key. Repeat to replace
    /// this service's transcript set; omit it to revoke every grant.
    #[arg(long = "transcript-mission", value_name = "MISSION")]
    transcript_missions: Vec<MissionKey>,
}

fn binding(raw: &str) -> Result<(MissionKey, String)> {
    let (mission, target) = raw.split_once('=').context("expected MISSION=NATIVE-ID")?;
    Ok((
        mission
            .parse()
            .map_err(|error: &'static str| anyhow!(error))?,
        target.into(),
    ))
}

pub(super) fn enroll(args: EnrollArgs) -> Result<()> {
    let home = crate::storage::jcode_dir()?;
    let scopes: BTreeSet<_> = args.missions.into_iter().collect();
    let transcripts: BTreeSet<_> = args.transcript_missions.into_iter().collect();
    let bindings: BTreeMap<_, _> = args.bindings.into_iter().collect();
    if let Some(endpoint) = args.endpoint {
        governance::enroll(
            &home,
            Credential::Iroh(daemon_id(endpoint)),
            args.service.clone(),
            scopes,
            transcripts,
            bindings,
        )?;
        PeerAllowlist::allow(
            &peers_dir()?,
            endpoint,
            &args.service.to_string(),
            PeerRole::Governance,
        )?;
        println!("Enrolled {endpoint} for governance.");
        return Ok(());
    }
    #[cfg(unix)]
    if let Some(path) = args.local_token_file {
        use std::os::unix::fs::MetadataExt;

        let file = std::fs::metadata(&path)?;
        anyhow::ensure!(
            file.is_file() && file.uid() == jcode_sys::geteuid() && file.mode() & 0o777 == 0o600,
            "local credential must be a mode-0600 regular file owned by the daemon user"
        );
        let token = std::fs::read_to_string(&path)?
            .trim()
            .parse()
            .map_err(|_| anyhow!("invalid local governance credential"))?;
        governance::enroll(
            &home,
            Credential::Local(token),
            args.service,
            scopes,
            transcripts,
            bindings,
        )?;
        println!("Enrolled local governance credential.");
        return Ok(());
    }
    Err(anyhow!("select a governance credential"))
}

pub(super) async fn accept(
    connection: Connection,
    role: PeerRole,
    peers: watch::Receiver<Arc<PeerAllowlist>>,
    governance: Option<Arc<Governance>>,
) {
    if role != PeerRole::Governance {
        connection.close(3u32.into(), b"governance needs the governance role");
        return;
    }
    let credential = Credential::Iroh(daemon_id(connection.remote_id()));
    let Some(governance) = governance.filter(|handler| handler.admits(credential)) else {
        connection.close(3u32.into(), b"governance needs an enrolled governance key");
        return;
    };
    serve_peer(connection, role, peers, move |mut send, recv| {
        let governance = governance.clone();
        async move {
            if let Err(error) = governance.serve(credential, recv, &mut send).await {
                crate::logging::debug(&format!("iroh governance stream ended: {error:#}"));
            }
        }
        .boxed()
    })
    .await;
}
