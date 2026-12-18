//! R's side of route negotiation: pick an exact route and tool set both sides
//! permit, or refuse with a typed cause and what each side made available.
//!
//! Constraints are plain data so F4d's prepare step, the CLI and tests pass
//! the same inputs. Effort lowering reuses the local spawn rule verbatim
//! ([`crate::agent::provider::capped_worker_effort`]).

use std::collections::{BTreeMap, HashSet};

use jcode_federation_types::offers::{
    OfferTable, PlacementCause, PlacementRefusal, ResolvedPlacement, RouteAvailability, RouteOffer,
    RoutePattern, ToolManifestEntry,
};
use jcode_session_types::SpawnGrant;

use crate::config::AgentsConfig;

/// R's owner policy: model allowlist, tool selection and the default effort
/// for a worker when the request names none.
#[derive(Clone, Debug, Default)]
pub struct OwnerPolicy {
    pub model_allowlist: Vec<RoutePattern>,
    pub tools_allowed: Option<Vec<String>>,
    pub tools_disabled: Vec<String>,
    pub default_effort: Option<String>,
}

impl OwnerPolicy {
    /// Build R's policy from the daemon configuration. An empty model
    /// allowlist is unrestricted, as for local workers.
    pub fn from_config() -> Result<Self, String> {
        let config = crate::config::config();
        let model_allowlist = match config.agents.worker_model_choices() {
            Some(choices) => super::parse_allowlist(&choices.models)?,
            None => Vec::new(),
        };
        let selection = config.tools.selection();
        let tools_allowed = selection.allowed_tools.map(|allowed| {
            let mut names: Vec<String> = allowed
                .into_iter()
                .map(|name| canonical_tool(&name))
                .collect();
            names.sort();
            names.dedup();
            names
        });
        let mut disabled: Vec<String> = selection
            .disabled_tools
            .into_iter()
            .map(|name| canonical_tool(&name))
            .collect();
        disabled.sort();
        disabled.dedup();
        Ok(Self {
            model_allowlist,
            tools_allowed,
            tools_disabled: disabled,
            default_effort: config.agents.swarm_effort.clone(),
        })
    }
}

/// The constraints carried by one asking seat and its ancestors.
#[derive(Clone, Debug, Default)]
pub struct GrantConstraints {
    /// Every list must match the offered route, as in [`SpawnModelPolicy`].
    pub route_allowlists: Vec<Vec<RoutePattern>>,
    /// Strictest ancestor effort cap.
    pub effort_cap: Option<String>,
    /// Tool ceiling: `None` inherits, `Some(empty)` allows no tools.
    pub tools: Option<Vec<String>>,
    pub exclude_tools: Vec<String>,
}

impl GrantConstraints {
    pub fn open() -> Self {
        Self::default()
    }

    /// Extract constraints from one effective grant.
    pub fn from_grant(grant: &SpawnGrant) -> anyhow::Result<Self> {
        let route_allowlists = grant
            .model_policy
            .route_allowlists
            .iter()
            .map(|list| {
                list.iter()
                    .map(|entry| {
                        entry.parse::<RoutePattern>().map_err(|error| {
                            anyhow::anyhow!("invalid grant route {entry:?}: {error}")
                        })
                    })
                    .collect::<anyhow::Result<Vec<_>>>()
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Self {
            route_allowlists,
            effort_cap: grant.model_policy.effort_cap.clone(),
            tools: grant
                .tools
                .as_ref()
                .map(|tools| tools.iter().map(|name| canonical_tool(name)).collect()),
            exclude_tools: grant
                .exclude_tools
                .iter()
                .map(|name| canonical_tool(name))
                .collect(),
        })
    }

    /// Intersect a seat's effective grant with every ancestor grant.
    pub fn from_grants<'a>(
        grants: impl IntoIterator<Item = &'a SpawnGrant>,
    ) -> anyhow::Result<Self> {
        let mut combined = Self::open();
        for grant in grants {
            let one = Self::from_grant(grant)?;
            combined.route_allowlists.extend(one.route_allowlists);
            combined.effort_cap = stricter_cap(combined.effort_cap, one.effort_cap)?;
            combined.tools = match (combined.tools, one.tools) {
                (Some(leader), Some(next)) => {
                    let leader: HashSet<String> = leader.into_iter().collect();
                    let next: HashSet<String> = next.into_iter().collect();
                    crate::tool::intersect_tool_allowlists(Some(&leader), Some(&next)).map(|set| {
                        let mut names: Vec<String> = set.into_iter().collect();
                        names.sort();
                        names
                    })
                }
                (Some(leader), None) => Some(leader),
                (None, Some(next)) => Some(next),
                (None, None) => None,
            };
            combined.exclude_tools.extend(one.exclude_tools);
        }
        combined.exclude_tools.sort();
        combined.exclude_tools.dedup();
        Ok(combined)
    }
}

fn stricter_cap(left: Option<String>, right: Option<String>) -> anyhow::Result<Option<String>> {
    let rank = |cap: Option<&String>| -> anyhow::Result<Option<(u8, String)>> {
        cap.map(|cap| {
            jcode_provider_core::reasoning_effort_rank(cap)
                .map(|rank| (rank, cap.clone()))
                .ok_or_else(|| anyhow::anyhow!("invalid grant effort cap {cap:?}"))
        })
        .transpose()
    };
    Ok(match (rank(left.as_ref())?, rank(right.as_ref())?) {
        (Some((left_rank, left)), Some((right_rank, right))) => {
            Some(if right_rank < left_rank { right } else { left })
        }
        (Some((_, left)), None) => Some(left),
        (None, Some((_, right))) => Some(right),
        (None, None) => None,
    })
}

/// What R asks W to place before any worker starts.
#[derive(Clone, Debug, Default)]
pub struct PlacementRequest {
    /// Exact route or bare model; absent chooses the first permitted offer.
    pub model: Option<String>,
    /// Requested effort; absent uses the owner's default.
    pub effort: Option<String>,
    /// Tool names or selectors that must match at least one tool in the
    /// intersection. A missing one refuses.
    pub required_tools: Vec<String>,
    /// Tools disclosed when dropped from the intersection.
    pub optional_tools: Vec<String>,
}

/// Everything [`resolve_placement`] needs.
pub struct PlacementInput<'a> {
    /// R's effort caps and pool, applied with the local spawn rule.
    pub agents: &'a AgentsConfig,
    pub owner: &'a OwnerPolicy,
    pub grant: &'a GrantConstraints,
    pub offers: &'a OfferTable,
    pub request: &'a PlacementRequest,
}

/// Pick the exact route, effort and tool set W and R both permit.
pub fn resolve_placement(input: PlacementInput<'_>) -> Result<ResolvedPlacement, PlacementRefusal> {
    let PlacementInput {
        agents,
        owner,
        grant,
        offers,
        request,
    } = input;
    let available = availability(offers, owner, grant);

    let pattern = match clean(request.model.as_deref()) {
        Some(raw) => Some(raw.parse::<RoutePattern>().map_err(|error| {
            refuse(
                PlacementCause::ModelNotOffered,
                format!(
                    "requested model {raw:?}: {error}. W offers: {}.",
                    offered_list(&available)
                ),
                available.clone(),
            )
        })?),
        None => None,
    };
    let mut candidates: Vec<&RouteOffer> = offers
        .offers()
        .iter()
        .filter(|offer| {
            pattern
                .as_ref()
                .is_none_or(|pattern| pattern.matches(&offer.route))
        })
        .collect();
    if candidates.is_empty() {
        return Err(refuse(
            PlacementCause::ModelNotOffered,
            format!(
                "W does not offer a route matching {}. W offers: {}.",
                request.model.as_deref().unwrap_or("(any)"),
                offered_list(&available),
            ),
            available,
        ));
    }

    if !owner.model_allowlist.is_empty() {
        candidates.retain(|offer| {
            owner
                .model_allowlist
                .iter()
                .any(|p| p.matches(&offer.route))
        });
        if candidates.is_empty() {
            return Err(refuse(
                PlacementCause::ModelNotAllowedByOwner,
                format!(
                    "the owner allowlist on R excludes the offered match. Owner allows: {}; W offers: {}.",
                    owner
                        .model_allowlist
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", "),
                    offered_list(&available),
                ),
                available,
            ));
        }
    }

    if !grant.route_allowlists.is_empty() {
        candidates.retain(|offer| {
            grant
                .route_allowlists
                .iter()
                .all(|list| list.is_empty() || list.iter().any(|p| p.matches(&offer.route)))
        });
        if candidates.is_empty() {
            return Err(refuse(
                PlacementCause::ModelNotAllowedByGrant,
                format!(
                    "an ancestor grant excludes the offered match. Grant allows: {}; W offers: {}.",
                    grant_list(&grant.route_allowlists),
                    offered_list(&available),
                ),
                available,
            ));
        }
    }

    let meterable: Vec<&RouteOffer> = candidates
        .iter()
        .copied()
        .filter(|offer| budget_can_meter(&offer.api_method))
        .collect();
    if meterable.is_empty() {
        let transports = transports(&candidates);
        return Err(refuse(
            PlacementCause::TransportNotMetered,
            format!(
                "the budget can meter only the OpenAI-compatible transport; the offered match uses {transports}. W offers: {}.",
                offered_list(&available),
            ),
            available,
        ));
    }
    let mut last_effort_refusal = None;
    let mut chosen = None;
    for candidate in &meterable {
        match resolve_effort(agents, owner, grant, candidate, request, &available) {
            Ok(effort) => {
                chosen = Some((*candidate, effort));
                break;
            }
            Err(refusal) => last_effort_refusal = Some(refusal),
        }
    }
    let Some((offer, effort)) = chosen else {
        return Err(last_effort_refusal.unwrap_or_else(|| {
            refuse(
                PlacementCause::EffortUnsupported,
                format!(
                    "no offered route for {} can satisfy the effort policy",
                    request.model.as_deref().unwrap_or("(any)")
                ),
                available,
            )
        }));
    };

    let manifest: BTreeMap<String, &ToolManifestEntry> = offers
        .tools()
        .entries()
        .iter()
        .map(|entry| (canonical_tool(&entry.name), entry))
        .collect();
    let r_permits = |name: &str| tool_permitted(owner, grant, name);
    let intersection: Vec<String> = manifest
        .keys()
        .filter(|name| r_permits(name))
        .cloned()
        .collect();

    let required = canonical_names(&request.required_tools);
    let missing: Vec<String> = required
        .iter()
        .filter(|selector| {
            !intersection
                .iter()
                .any(|name| crate::tool::tool_selector_covers(selector, name))
        })
        .cloned()
        .collect();
    if !missing.is_empty() {
        let not_offered: Vec<String> = missing
            .iter()
            .filter(|selector| {
                !manifest
                    .keys()
                    .any(|name| crate::tool::tool_selector_covers(selector, name))
            })
            .cloned()
            .collect();
        let not_permitted: Vec<String> = missing
            .iter()
            .filter(|selector| {
                manifest
                    .keys()
                    .any(|name| crate::tool::tool_selector_covers(selector, name))
            })
            .cloned()
            .collect();
        let cause = if not_permitted.is_empty() {
            PlacementCause::RequiredToolNotOffered
        } else {
            PlacementCause::RequiredToolNotPermitted
        };
        let detail = format!(
            "mandatory tool(s) {} cannot be placed: W does not offer [{}]; R policy or grant does not permit [{}]",
            missing.join(", "),
            list_or_none(&not_offered),
            list_or_none(&not_permitted),
        );
        return Err(refuse(cause, detail, available).with_missing_tools(missing));
    }
    let optional = canonical_names(&request.optional_tools);
    let dropped_optional_tools: Vec<String> = optional
        .into_iter()
        .filter(|name| !intersection.contains(name))
        .collect();

    Ok(ResolvedPlacement {
        offer_revision: offers.revision(),
        manifest_digest: offers.tools().digest(),
        route_id: offer.route_id,
        route: offer.route.clone(),
        api_method: offer.api_method.clone(),
        effort,
        tools: intersection,
        dropped_optional_tools,
    })
}

fn resolve_effort(
    agents: &AgentsConfig,
    owner: &OwnerPolicy,
    grant: &GrantConstraints,
    offer: &RouteOffer,
    request: &PlacementRequest,
    available: &RouteAvailability,
) -> Result<Option<String>, PlacementRefusal> {
    let wanted =
        clean(request.effort.as_deref()).or_else(|| clean(owner.default_effort.as_deref()));
    // Local spawn default when neither the request nor config names one.
    let wanted = wanted.unwrap_or("low").to_owned();
    let runtime_name = super::provider_name_for_effort(&offer.api_method, offer.route.provider());
    let owner_cap = super::strictest_effort_cap(
        agents,
        offer.route.provider(),
        runtime_name,
        offer.route.model(),
    );
    let owner_rank = owner_cap.and_then(|cap| jcode_provider_core::reasoning_effort_rank(cap));
    let w_cap = offer
        .effort_cap
        .as_deref()
        .filter(|cap| jcode_provider_core::reasoning_effort_rank(cap).is_some());
    let w_rank = w_cap.and_then(jcode_provider_core::reasoning_effort_rank);
    if owner_cap.is_some() && owner_rank.is_none() {
        let invalid_cap = owner_cap.map_or("", String::as_str);
        return Err(refuse(
            PlacementCause::EffortUnsupported,
            format!(
                "invalid requester effort cap {:?} for {}",
                invalid_cap, offer.route
            ),
            available.clone(),
        ));
    }
    let mut capped_agents = agents.clone();
    if let Some(level) = w_cap
        && owner_rank.is_none_or(|rank| w_rank.is_some_and(|w_rank| w_rank < rank))
    {
        capped_agents.swarm_effort_caps.insert(
            format!("{}:{}", offer.route.provider(), offer.route.model()),
            level.to_owned(),
        );
    }
    let cap_rank = match (owner_rank, w_rank) {
        (Some(owner), Some(w)) => Some(owner.min(w)),
        (Some(owner), None) => Some(owner),
        (None, Some(w)) => Some(w),
        (None, None) => None,
    };
    let mut cap_agents = capped_agents;
    cap_agents.swarm_pool.clear();
    let base = crate::agent::provider::capped_worker_effort(
        &cap_agents,
        Some(offer.route.provider()),
        runtime_name,
        offer.route.model(),
        &wanted,
        &[],
    )
    .map_err(|error| {
        refuse(
            PlacementCause::EffortUnsupported,
            format!(
                "effort {wanted:?} cannot be placed on {}: {error}. Route offers efforts: {}.",
                offer.route,
                list_or_none(&offer.efforts),
            ),
            available.clone(),
        )
    })?;
    let base = crate::prompt::swarm_root_reasoning_effort(&base)
        .unwrap_or(&base)
        .to_owned();
    let r_pool = agents
        .swarm_pool_efforts(offer.route.provider(), offer.route.model())
        .or_else(|| agents.swarm_pool_efforts(runtime_name, offer.route.model()));
    let w_levels = (!offer.efforts.is_empty()).then_some(offer.efforts.as_slice());
    let lowered = match (r_pool, w_levels) {
        (Some(r_levels), Some(w_levels)) => {
            let allowed: Vec<String> = w_levels
                .iter()
                .filter(|level| {
                    r_levels
                        .iter()
                        .any(|r_level| r_level.eq_ignore_ascii_case(level))
                })
                .cloned()
                .collect();
            if allowed.is_empty() {
                return Err(refuse(
                    PlacementCause::EffortUnsupported,
                    format!(
                        "no effort is permitted by both R's pool ({}) and W's pool ({}) for {}",
                        r_levels.join(", "),
                        w_levels.join(", "),
                        offer.route,
                    ),
                    available.clone(),
                ));
            }
            choose_pool_effort(&allowed, &base, cap_rank, offer, available)?
        }
        (Some(r_levels), None) => {
            let allowed: Vec<String> = r_levels
                .iter()
                .map(|level| level.trim().to_ascii_lowercase())
                .collect();
            choose_pool_effort(&allowed, &base, cap_rank, offer, available)?
        }
        (None, Some(w_levels)) => choose_pool_effort(w_levels, &base, cap_rank, offer, available)?,
        (None, None) => base,
    };
    if let Some(cap) = grant.effort_cap.as_deref() {
        let cap_rank = jcode_provider_core::reasoning_effort_rank(cap).ok_or_else(|| {
            refuse(
                PlacementCause::EffortUnsupported,
                format!("invalid grant effort cap {cap:?}"),
                available.clone(),
            )
        })?;
        let placed_rank = jcode_provider_core::reasoning_effort_rank(&lowered);
        if placed_rank.is_none_or(|rank| rank > cap_rank) {
            return Err(refuse(
                PlacementCause::GrantEffortCap,
                format!(
                    "effort {lowered:?} exceeds the ancestor grant effort cap {cap:?}. Route offers efforts: {}.",
                    list_or_none(&offer.efforts),
                ),
                available.clone(),
            ));
        }
    }
    Ok(Some(lowered))
}

fn tool_permitted(owner: &OwnerPolicy, grant: &GrantConstraints, name: &str) -> bool {
    if let Some(allowed) = &owner.tools_allowed
        && !allowed
            .iter()
            .any(|entry| crate::tool::tool_selector_covers(&canonical_tool(entry), name))
    {
        return false;
    }
    if owner
        .tools_disabled
        .iter()
        .any(|entry| crate::tool::tool_selector_covers(&canonical_tool(entry), name))
    {
        return false;
    }
    if let Some(ceiling) = &grant.tools
        && !ceiling
            .iter()
            .any(|entry| crate::tool::tool_selector_covers(&canonical_tool(entry), name))
    {
        return false;
    }
    !grant
        .exclude_tools
        .iter()
        .any(|entry| crate::tool::tool_selector_covers(&canonical_tool(entry), name))
}

fn choose_pool_effort(
    allowed: &[String],
    wanted: &str,
    cap_rank: Option<u8>,
    offer: &RouteOffer,
    available: &RouteAvailability,
) -> Result<String, PlacementRefusal> {
    crate::agent::provider::pool_effort(allowed, wanted, &[], cap_rank).ok_or_else(|| {
        refuse(
            PlacementCause::EffortUnsupported,
            format!(
                "effort {wanted:?} cannot be placed on {}: permitted efforts are {}.",
                offer.route,
                list_or_none(allowed),
            ),
            available.clone(),
        )
    })
}

fn canonical_tool(name: &str) -> String {
    let trimmed = name.trim();
    let unqualified = trimmed.strip_prefix("functions.").unwrap_or(trimmed);
    jcode_tool_types::resolve_tool_name(unqualified).to_owned()
}

fn canonical_names(names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = names.iter().map(|name| canonical_tool(name)).collect();
    out.sort();
    out.dedup();
    out
}

fn budget_can_meter(api_method: &str) -> bool {
    api_method == "openai-compatible" || api_method.starts_with("openai-compatible:")
}

fn clean(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn availability(
    table: &OfferTable,
    owner: &OwnerPolicy,
    grant: &GrantConstraints,
) -> RouteAvailability {
    RouteAvailability {
        offered: table
            .offers()
            .iter()
            .map(|offer| offer.route.clone())
            .collect(),
        owner_allowlist: owner.model_allowlist.clone(),
        grant_allowlists: grant.route_allowlists.clone(),
        offered_tools: table
            .tools()
            .entries()
            .iter()
            .map(|entry| entry.name.clone())
            .collect(),
    }
}

fn refuse(cause: PlacementCause, detail: String, available: RouteAvailability) -> PlacementRefusal {
    PlacementRefusal::new(cause, detail, available)
}

fn offered_list(available: &RouteAvailability) -> String {
    if available.offered.is_empty() {
        return "none".to_owned();
    }
    available
        .offered
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn grant_list(lists: &[Vec<RoutePattern>]) -> String {
    if lists.is_empty() {
        return "all".to_owned();
    }
    lists
        .iter()
        .map(|list| {
            if list.is_empty() {
                "all".to_owned()
            } else {
                list.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" ")
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn transports(offers: &[&RouteOffer]) -> String {
    let mut methods: Vec<&str> = offers
        .iter()
        .map(|offer| offer.api_method.as_str())
        .collect();
    methods.sort_unstable();
    methods.dedup();
    methods.join(", ")
}

fn list_or_none(items: &[String]) -> String {
    if items.is_empty() {
        "none".to_owned()
    } else {
        items.join(", ")
    }
}
