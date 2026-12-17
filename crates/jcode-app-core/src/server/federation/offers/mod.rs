//! W's offer table and W's confirmation of a resolved placement.
//!
//! W publishes what it is logged in to and what its host policy allows. The
//! table carries no token, account label or path: the route id is an opaque
//! per-daemon hash and every route field is canonical. R resolves a placement
//! from this table (see [`resolve`]); W confirms it here and refuses a
//! placement bound to a revision it no longer serves.

pub mod resolve;

#[cfg(test)]
mod tests;

use std::{
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::OnceCell;

use crate::config::AgentsConfig;
use crate::provider::{ModelRoute, Provider};
use jcode_federation_types::offers::{
    self as wire, OfferTable, PlacementCause, PlacementRefusal, ResolveReply, ResolveRequest,
    ResolvedPlacement, RouteAvailability, RouteId, RouteOffer, RoutePattern, RouteSpec,
    ToolManifestEntry,
};

pub use resolve::{
    GrantConstraints, OwnerPolicy, PlacementInput, PlacementRequest, resolve_placement,
};

/// Tools whose implementation depends on an account or profile local to W.
const ACCOUNT_TOOLS: &[&str] = &[
    "browser",
    "calendar",
    "desktop",
    "desktop_selfdev",
    "gmail",
    "macos_computer_use",
    "maintainer_feedback",
    "selfdev",
];

/// How long a offer request waits for the daemon's tool list to finish loading.
const TOOL_WAIT: Duration = Duration::from_secs(5);

/// The executing daemon's side of route negotiation.
pub struct Offers {
    provider: Arc<dyn Provider>,
    mcp_pool: Arc<OnceCell<Arc<crate::mcp::SharedMcpPool>>>,
    salt: [u8; 32],
    tools: OnceLock<Vec<ToolManifestEntry>>,
}

impl Offers {
    /// Start loading the tool manifest in the background.
    pub fn start(
        provider: Arc<dyn Provider>,
        mcp_pool: Arc<OnceCell<Arc<crate::mcp::SharedMcpPool>>>,
    ) -> Arc<Self> {
        let offers = Arc::new(Self {
            provider,
            mcp_pool,
            salt: rand::random(),
            tools: OnceLock::new(),
        });
        let prewarm = Arc::clone(&offers);
        tokio::spawn(async move {
            if let Err(error) = prewarm.load_tools().await {
                crate::logging::warn(&format!("federation offers tool list failed: {error}"));
            }
        });
        offers
    }

    /// Build the tool manifest from the daemon's tool registry.
    pub async fn load_tools(&self) -> Result<(), String> {
        let registry = crate::tool::Registry::new(Arc::clone(&self.provider)).await;
        registry
            .register_mcp_tools_for_dir(
                None,
                self.mcp_pool.get().cloned(),
                Some("federation-offers".to_string()),
                None,
            )
            .await;
        registry
            .wait_for_cold_mcp_servers(Duration::from_secs(10))
            .await;
        let definitions = registry.definitions(None).await;
        let mut entries = Vec::with_capacity(definitions.len());
        for definition in definitions {
            let needs_local_account = needs_local_account(&definition.name);
            match ToolManifestEntry::new(
                &definition.name,
                &definition.input_schema,
                needs_local_account,
            ) {
                Ok(entry) => entries.push(entry),
                Err(error) => {
                    crate::logging::warn(&format!(
                        "federation offers skipped tool {:?}: {error}",
                        definition.name
                    ));
                }
            }
        }
        let _ = self.tools.set(entries);
        Ok(())
    }

    /// W's current offer table: available routes filtered by host policy and
    /// the tool manifest.
    pub fn describe(&self) -> Result<OfferTable, PlacementRefusal> {
        let config = crate::config::config();
        let host = HostPolicy::from_config().map_err(|detail| {
            PlacementRefusal::new(
                PlacementCause::OffersUnavailable,
                format!("W host policy: {detail}"),
                RouteAvailability::default(),
            )
        })?;
        let Some(entries) = self.tool_entries() else {
            return Err(PlacementRefusal::new(
                PlacementCause::OffersUnavailable,
                "this daemon is still loading its tool list",
                RouteAvailability::default(),
            ));
        };
        let routes = self.provider.model_routes();
        let offers = build_offers(&routes, &host, &config.agents, self.salt).map_err(|error| {
            PlacementRefusal::new(
                PlacementCause::OffersUnavailable,
                format!("offer table: {error}"),
                RouteAvailability::default(),
            )
        })?;
        let entries: Vec<ToolManifestEntry> = entries
            .iter()
            .filter(|entry| host.allows_tool(&entry.name))
            .cloned()
            .collect();
        OfferTable::build(offers, entries).map_err(|error| {
            PlacementRefusal::new(
                PlacementCause::OffersUnavailable,
                format!("offer table: {error}"),
                RouteAvailability::default(),
            )
        })
    }

    /// Confirm a placement R resolved against the current offer table.
    pub fn confirm(&self, request: ResolveRequest) -> ResolveReply {
        match self.check_placement(&request.placement) {
            Ok(()) => ResolveReply::Confirmed {
                placement: request.placement,
            },
            Err(refusal) => ResolveReply::Refused { refusal },
        }
    }

    /// Recheck a placement before any worker starts. Failure is a typed
    /// refusal naming the current revision and what W offers instead.
    pub fn check_placement(&self, placement: &ResolvedPlacement) -> Result<(), PlacementRefusal> {
        let table = self.describe()?;
        confirm_placement(&table, placement)
    }

    fn tool_entries(&self) -> Option<&Vec<ToolManifestEntry>> {
        if let Some(entries) = self.tools.get() {
            return Some(entries);
        }
        let deadline = Instant::now() + TOOL_WAIT;
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            if let Some(entries) = self.tools.get() {
                return Some(entries);
            }
        }
        self.tools.get()
    }
}

/// Whether a tool needs an account or profile local to W.
pub fn needs_local_account(name: &str) -> bool {
    ACCOUNT_TOOLS.contains(&name) || name.starts_with("mcp__")
}

fn availability(
    table: &OfferTable,
    owner: Option<&OwnerPolicy>,
    grant: Option<&GrantConstraints>,
) -> RouteAvailability {
    RouteAvailability {
        offered: table
            .offers()
            .iter()
            .map(|offer| offer.route.clone())
            .collect(),
        owner_allowlist: owner
            .map(|owner| owner.model_allowlist.clone())
            .unwrap_or_default(),
        grant_allowlists: grant
            .map(|grant| grant.route_allowlists.clone())
            .unwrap_or_default(),
        offered_tools: table
            .tools()
            .entries()
            .iter()
            .map(|entry| entry.name.clone())
            .collect(),
    }
}

/// Check a placement against one offer table. This is the function F4d's
/// prepare step and per-call recheck call on W.
pub fn confirm_placement(
    table: &OfferTable,
    placement: &ResolvedPlacement,
) -> Result<(), PlacementRefusal> {
    let available = availability(table, None, None);
    if placement.offer_revision != table.revision() {
        return Err(PlacementRefusal::new(
            PlacementCause::OfferRevisionStale,
            format!(
                "placement names offer revision {}, this daemon serves {}. Resolve again.",
                placement.offer_revision.0,
                table.revision().0
            ),
            available,
        ));
    }
    if placement.manifest_digest != table.tools().digest() {
        return Err(PlacementRefusal::new(
            PlacementCause::OfferRevisionStale,
            "placement names a tool manifest this daemon no longer serves. Resolve again.",
            available,
        ));
    }
    let Some(offer) = table.offer(placement.route_id) else {
        return Err(PlacementRefusal::new(
            PlacementCause::RouteWithdrawn,
            format!("route {} is no longer offered", placement.route),
            available,
        ));
    };
    if offer.route != placement.route || offer.api_method != placement.api_method {
        return Err(PlacementRefusal::new(
            PlacementCause::RouteWithdrawn,
            format!(
                "route {} no longer names {} on this daemon",
                placement.route, placement.api_method
            ),
            available,
        ));
    }
    if let Some(cap) = offer.effort_cap.as_deref() {
        let cap_rank = jcode_provider_core::reasoning_effort_rank(cap);
        let placed_rank = placement
            .effort
            .as_deref()
            .and_then(jcode_provider_core::reasoning_effort_rank);
        if cap_rank.is_none_or(|cap_rank| placed_rank.is_none_or(|rank| rank > cap_rank)) {
            return Err(PlacementRefusal::new(
                PlacementCause::EffortUnsupported,
                format!(
                    "route {} caps effort at {cap:?}; placement asked for {:?}",
                    offer.route,
                    placement.effort.as_deref().unwrap_or("(none)"),
                ),
                available,
            ));
        }
    }
    if !offer.efforts.is_empty() {
        let Some(effort) = placement.effort.as_deref() else {
            return Err(PlacementRefusal::new(
                PlacementCause::EffortUnsupported,
                format!(
                    "route {} restricts effort and requires an explicit level; it offers: {}",
                    offer.route,
                    offer.efforts.join(", ")
                ),
                available,
            ));
        };
        if !offer
            .efforts
            .iter()
            .any(|level| level.eq_ignore_ascii_case(effort))
        {
            return Err(PlacementRefusal::new(
                PlacementCause::EffortUnsupported,
                format!(
                    "route {} does not offer effort {effort:?}; it offers: {}",
                    offer.route,
                    offer.efforts.join(", ")
                ),
                available,
            ));
        }
    }
    let missing: Vec<String> = placement
        .tools
        .iter()
        .filter(|name| !table.tools().contains(name))
        .cloned()
        .collect();
    if !missing.is_empty() {
        return Err(PlacementRefusal::new(
            PlacementCause::RequiredToolNotOffered,
            format!("this daemon does not offer tool(s): {}", missing.join(", ")),
            available,
        )
        .with_missing_tools(missing));
    }
    Ok(())
}

/// What W's host policy allows for remote workers: its model allowlist and
/// tool selection come from the daemon's own configuration.
pub(crate) struct HostPolicy {
    allowed_models: Vec<RoutePattern>,
    tools_allowed: Option<std::collections::HashSet<String>>,
    tools_disabled: std::collections::HashSet<String>,
}

impl HostPolicy {
    pub(crate) fn from_config() -> Result<Self, String> {
        let config = crate::config::config();
        let allowed_models = parse_allowlist(&config.agents.spawn_allowed_models)?;
        let selection = config.tools.selection();
        Ok(Self {
            allowed_models,
            tools_allowed: selection.allowed_tools,
            tools_disabled: selection.disabled_tools,
        })
    }

    fn allows_model(&self, route: &RouteSpec) -> bool {
        self.allowed_models.is_empty()
            || self
                .allowed_models
                .iter()
                .any(|pattern| pattern.matches(route))
    }

    fn allows_tool(&self, name: &str) -> bool {
        self.tools_allowed.as_ref().is_none_or(|allowed| {
            allowed
                .iter()
                .any(|selector| crate::tool::tool_selector_covers(selector, name))
        }) && !self
            .tools_disabled
            .iter()
            .any(|denied| crate::tool::tool_selector_covers(denied, name))
    }
}

/// Parse a configured allowlist strictly. A non-empty list with an invalid
/// entry is a policy error, never an empty (unrestricted) allowlist.
pub(crate) fn parse_allowlist(entries: &[String]) -> Result<Vec<RoutePattern>, String> {
    entries
        .iter()
        .map(|entry| {
            entry
                .parse::<RoutePattern>()
                .map_err(|error| format!("invalid model allowlist entry {entry:?}: {error}"))
        })
        .collect()
}

/// Convert the daemon's available routes into wire offers. No account label,
/// detail line or path is read into the result: the route id hashes a local
/// discriminator under the daemon's salt.
pub(crate) fn build_offers(
    routes: &[ModelRoute],
    host: &HostPolicy,
    agents: &AgentsConfig,
    salt: [u8; 32],
) -> Result<Vec<RouteOffer>, wire::RouteError> {
    let mut offers = Vec::new();
    for route in routes {
        if !route.available {
            continue;
        }
        let api_method = wire::canonical_api_method(&route.api_method);
        let Ok(provider) = wire::provider_for_api_method(&api_method) else {
            continue;
        };
        let Ok(spec) = RouteSpec::new(&provider, &route.model) else {
            continue;
        };
        if !host.allows_model(&spec) {
            continue;
        }
        let Some((efforts, effort_cap)) = offered_efforts(
            agents,
            &spec,
            &api_method,
            route.reasoning_efforts.as_deref(),
        ) else {
            continue;
        };
        let prices = price_bounds(route);
        let hidden = hidden_account(route);
        let route_id = route_id(salt, &spec, &api_method, &hidden);
        offers.push(
            RouteOffer::new(route_id, &route.api_method, &route.model, efforts, prices)?
                .with_effort_cap(effort_cap)?,
        );
    }
    offers.sort_by(|left, right| {
        left.route
            .cmp(&right.route)
            .then_with(|| left.route_id.cmp(&right.route_id))
    });
    Ok(offers)
}

fn offered_efforts(
    agents: &AgentsConfig,
    route: &RouteSpec,
    api_method: &str,
    declared: Option<&[String]>,
) -> Option<(Vec<String>, Option<String>)> {
    let runtime_name = provider_name_for_effort(api_method, route.provider());
    let host_cap = match strictest_effort_cap(agents, route.provider(), runtime_name, route.model())
    {
        Some(cap) if jcode_provider_core::reasoning_effort_rank(cap).is_some() => {
            Some(cap.trim().to_ascii_lowercase())
        }
        Some(_) => return None,
        None => None,
    };
    let cap = host_cap
        .as_deref()
        .and_then(jcode_provider_core::reasoning_effort_rank);
    let pool = agents
        .swarm_pool_efforts(route.provider(), route.model())
        .or_else(|| agents.swarm_pool_efforts(runtime_name, route.model()));
    let policy_levels: Option<Vec<&str>> = match declared {
        Some(declared) if !declared.is_empty() => {
            Some(declared.iter().map(String::as_str).collect())
        }
        _ => pool.map(|levels| levels.iter().map(String::as_str).collect()),
    };
    let restricted_by_list = policy_levels.is_some();
    let declared = policy_levels.unwrap_or_default();
    let mut levels = Vec::new();
    for level in declared {
        let level = level.trim().to_ascii_lowercase();
        if level.is_empty() || levels.contains(&level) {
            continue;
        }
        if let Some(cap) = cap
            && jcode_provider_core::reasoning_effort_rank(&level).is_none_or(|rank| rank > cap)
        {
            continue;
        }
        if let Some(pool) = pool
            && !pool
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(&level))
        {
            continue;
        }
        levels.push(level);
    }
    if restricted_by_list && levels.is_empty() {
        return None;
    }
    Some((levels, host_cap))
}

/// Runtime provider name used in effort-cap and pool lookups, alongside the
/// canonical route provider.
pub(crate) fn provider_name_for_effort<'a>(api_method: &str, provider: &'a str) -> &'a str {
    if api_method.starts_with("openai-compatible:") {
        "openrouter"
    } else {
        provider
    }
}

/// Strictest cap under both the canonical provider key and the runtime
/// provider name.
pub(crate) fn strictest_effort_cap<'a>(
    agents: &'a AgentsConfig,
    provider: &str,
    runtime_name: &str,
    model: &str,
) -> Option<&'a String> {
    [
        crate::agent::provider::worker_effort_cap(agents, Some(provider), provider, model),
        crate::agent::provider::worker_effort_cap(agents, Some(provider), runtime_name, model),
    ]
    .into_iter()
    .flatten()
    .min_by_key(|cap| jcode_provider_core::reasoning_effort_rank(cap))
}

fn price_bounds(route: &ModelRoute) -> Option<wire::PriceBounds> {
    let cheapness = route.cheapness.as_ref()?;
    let bounds = wire::PriceBounds {
        input_per_mtok_micros: cheapness.input_price_per_mtok_micros,
        output_per_mtok_micros: cheapness.output_price_per_mtok_micros,
    };
    (!bounds.is_empty()).then_some(bounds)
}

fn hidden_account(route: &ModelRoute) -> String {
    let mut hidden = route.account.clone().unwrap_or_default();
    if let Some((_, label)) = route.api_method.split_once('@') {
        hidden.push('\0');
        hidden.push_str(label);
    }
    hidden
}

fn route_id(salt: [u8; 32], route: &RouteSpec, api_method: &str, hidden: &str) -> RouteId {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(salt);
    hasher.update([0]);
    hasher.update(route.to_string().as_bytes());
    hasher.update([0]);
    hasher.update(api_method.as_bytes());
    hasher.update([0]);
    hasher.update(hidden.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    RouteId::from_bytes(bytes)
}
