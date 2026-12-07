use jcode_provider_core::RouteSelection;
use jcode_routing_policy::{
    AccountId, GateOption, Intents, Policy, Request, Snapshot, gate_switch,
};

/// An available catalog route with a concrete credential and room for the turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateRoute {
    pub account: AccountId,
    pub selection: RouteSelection,
}

impl GateRoute {
    fn matches(&self, other: &Self) -> bool {
        self.account == other.account
            && self.selection.model == other.selection.model
            && self.selection.runtime_key == other.selection.runtime_key
            && self.selection.api_method == other.selection.api_method
    }

    fn eligibility(&self, facts: &GateFacts<'_>) -> Option<jcode_routing_policy::GateSwitch> {
        let model = &self.selection.model;
        let class = jcode_routing_meters::model_class(model);
        gate_switch(
            facts.policy,
            facts.snapshot,
            facts.intents,
            Request {
                model,
                model_class: class.as_deref(),
                ..facts.request
            },
            &self.account,
            facts.now,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OfferedRoute {
    pub(super) route: GateRoute,
    paid: bool,
}

impl OfferedRoute {
    pub(super) fn paid(&self) -> bool {
        self.paid
    }

    pub(super) fn find_latest(&self, routes: Vec<GateRoute>) -> Option<GateRoute> {
        routes.into_iter().find(|route| self.route.matches(route))
    }

    pub(super) fn still_eligible(&self, route: &GateRoute, facts: &GateFacts<'_>) -> bool {
        route
            .eligibility(facts)
            .is_some_and(|valid| self.paid || !valid.paid)
    }
}

pub(super) struct GateFacts<'a> {
    pub policy: &'a Policy,
    pub snapshot: &'a Snapshot,
    pub intents: &'a Intents,
    pub request: Request<'a>,
    pub now: i64,
}

pub(super) fn offer_routes(
    gate: &mut super::GateRequest,
    mut routes: Vec<GateRoute>,
    same_model: impl Fn(&GateRoute) -> bool,
    facts: GateFacts<'_>,
) {
    routes.sort_by_key(|route| !same_model(route));
    let existing = std::mem::take(&mut gate.options);
    for route in routes {
        if (same_model(&route) && gate.account.as_ref() == Some(&route.account))
            || gate
                .routes
                .iter()
                .any(|offered| offered.route.matches(&route))
        {
            continue;
        }
        let Some(eligibility) = route.eligibility(&facts) else {
            continue;
        };
        if !gate
            .routes
            .iter()
            .any(|offer| offer.route.account == route.account)
        {
            let detail = format!(
                "{} · {} via {}",
                eligibility.detail, route.selection.model, route.selection.provider_label
            );
            gate.options.push(GateOption::Switch {
                account: route.account.clone(),
                detail: detail.clone(),
            });
            if same_model(&route) && existing.iter().any(|option| {
                matches!(option, GateOption::CompactSwitch { account, .. } if account == &route.account)
            }) {
                gate.options.push(GateOption::CompactSwitch { account: route.account.clone(), detail });
            }
        }
        gate.routes.push(OfferedRoute {
            route,
            paid: eligibility.paid,
        });
    }
    gate.options.extend(existing.into_iter().filter(|option| {
        !matches!(
            option,
            GateOption::Switch { .. } | GateOption::CompactSwitch { .. }
        )
    }));
}
