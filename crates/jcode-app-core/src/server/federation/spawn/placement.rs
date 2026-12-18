//! R resolves a placement from W's current offers before prepare, and W maps
//! a failed offer check to the same typed refusal vocabulary.

use futures::future::BoxFuture;
use jcode_federation_types::{
    DaemonId, RefusalKind, Reply, Request,
    budget::Envelope,
    offers::{OfferTable, PlacementCause, PlacementRefusal, ResolvedPlacement},
    spawn::SpawnRefusalKind,
};

use super::super::offers::{
    GrantConstraints, OwnerPolicy, PlacementInput, PlacementRequest, resolve_placement,
};
use super::refusal::Refusal;
use super::remote::{SpawnFailure, Transport};
use crate::config::AgentsConfig;

/// What R's admission decided for the seat once its placement is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AdmittedRemote {
    pub runtime_secs: Option<u64>,
    /// The effective budget R admits and sends; absent falls back to the
    /// caller's requested envelope (tests and legacy admissions).
    pub budget: Option<Envelope>,
    /// The placement's tools intersected with the effective grant selection;
    /// absent keeps the placement's resolved tool set.
    pub tools: Option<Vec<String>>,
}

/// The admission half of a remote spawn, called after R resolves the placement
/// and before any budget, lease or seat record is written.
pub(crate) trait RemoteAdmission: Send + Sync {
    fn admit<'a>(
        &'a self,
        placement: &'a ResolvedPlacement,
    ) -> BoxFuture<'a, Result<AdmittedRemote, SpawnFailure>>;
}

/// Fetch W's current offer table and resolve one placement from it. Nothing is
/// cached: a daemon that has not held offers for this peer yet simply asks now.
pub(super) async fn resolve_placement_against(
    transport: &dyn Transport,
    peer: DaemonId,
    host_label: &str,
    agents: &AgentsConfig,
    owner: &OwnerPolicy,
    grant: &GrantConstraints,
    request: &PlacementRequest,
) -> Result<ResolvedPlacement, SpawnFailure> {
    let table = describe_offers(transport, peer).await?;
    resolve_placement(PlacementInput {
        agents,
        owner,
        grant,
        offers: &table,
        request,
    })
    .map_err(|refusal| placement_failure(refusal, host_label))
}

async fn describe_offers(
    transport: &dyn Transport,
    peer: DaemonId,
) -> Result<OfferTable, SpawnFailure> {
    match transport.request(peer, Request::DescribeOffers).await {
        Ok(Reply::Offers(table)) => Ok(*table),
        Ok(Reply::Refused(refusal)) => {
            let kind = match refusal.kind {
                RefusalKind::NotVisible => SpawnRefusalKind::NotVisible,
                _ => SpawnRefusalKind::Unavailable,
            };
            Err(SpawnFailure::new(
                kind,
                format!("W offers unavailable: {}", refusal.detail),
            ))
        }
        Ok(other) => Err(SpawnFailure::new(
            SpawnRefusalKind::Unavailable,
            format!("W sent an unexpected reply to DescribeOffers: {other:?}"),
        )),
        Err(error) => Err(SpawnFailure::new(
            SpawnRefusalKind::Unavailable,
            format!("W did not answer DescribeOffers: {error:#}"),
        )),
    }
}

pub(super) fn placement_failure(refusal: PlacementRefusal, host_label: &str) -> SpawnFailure {
    let detail = match refusal.cause {
        PlacementCause::RequiredToolNotOffered | PlacementCause::RequiredToolNotPermitted
            if !host_label.is_empty() =>
        {
            format!(
                "host {host_label} refuses the tool grant: {}",
                placement_detail(&refusal)
            )
        }
        _ => placement_detail(&refusal),
    };
    SpawnFailure::new(refusal_kind(refusal.cause), detail).with_choices(offered_choices(&refusal))
}

pub(super) fn placement_refusal(refusal: PlacementRefusal) -> Refusal {
    Refusal::new(refusal_kind(refusal.cause), placement_detail(&refusal))
        .with_choices(offered_choices(&refusal))
}

fn refusal_kind(cause: PlacementCause) -> SpawnRefusalKind {
    match cause {
        PlacementCause::ModelNotOffered | PlacementCause::RouteWithdrawn => {
            SpawnRefusalKind::ModelUnavailable
        }
        PlacementCause::OfferRevisionStale => SpawnRefusalKind::PlacementChanged,
        PlacementCause::OffersUnavailable => SpawnRefusalKind::Unavailable,
        PlacementCause::ModelNotAllowedByOwner
        | PlacementCause::ModelNotAllowedByGrant
        | PlacementCause::TransportNotMetered
        | PlacementCause::GrantEffortCap
        | PlacementCause::EffortUnsupported
        | PlacementCause::RequiredToolNotPermitted
        | PlacementCause::RequiredToolNotOffered => SpawnRefusalKind::Unsupported,
    }
}

fn placement_detail(refusal: &PlacementRefusal) -> String {
    format!(
        "placement refused ({}): {}",
        refusal.cause.as_str(),
        refusal.detail
    )
}

fn offered_choices(refusal: &PlacementRefusal) -> Vec<String> {
    refusal
        .available
        .offered
        .iter()
        .map(ToString::to_string)
        .collect()
}
