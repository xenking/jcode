use super::*;
use jcode_harness_api::{RoutingGateChoice, RoutingIntentAction, RoutingRoutePin, RoutingView};

impl JcodeClient {
    fn require_routing(&self) -> Result<()> {
        if self.supports(crate::ROUTING_CAPABILITY) {
            Ok(())
        } else {
            Err(Error::new(
                ErrorKind::UnsupportedCapability,
                "This runtime does not support account routing.",
            ))
        }
    }

    /// Answer a `RoutingGate` event. Fails when the gate is no longer waiting,
    /// for example because another client answered first.
    /// For a switch, display the option's `detail` (including model, provider
    /// and any paid spend) and send its `account` unchanged. Success confirms
    /// delivery, not route application. A stale route can open a new gate.
    /// A `RoutingGate` update with the same `gate_id` and `wait` set confirms
    /// that the daemon accepted Wait and gives its next recheck time.
    pub fn answer_routing_gate(
        &self,
        session_id: &str,
        gate_id: &str,
        choice: RoutingGateChoice,
    ) -> Result<()> {
        self.require_routing()?;
        self.request_ok(ApiRequest::RoutingGateAnswer {
            session_id: session_id.to_string(),
            gate_id: gate_id.to_string(),
            choice,
        })
        .map(drop)
    }

    /// Set or read a routing intent for the session. Returns the status text
    /// the daemon prints for the action.
    pub fn routing_intent(&self, session_id: &str, action: RoutingIntentAction) -> Result<String> {
        self.require_routing()?;
        match self
            .request_ok(ApiRequest::RoutingIntent {
                session_id: session_id.to_string(),
                action,
            })?
            .event
        {
            ApiEvent::RoutingStatus { text } => Ok(text),
            other => Err(unexpected("routing_status", &other)),
        }
    }

    /// Set, clear, or inspect the server-owned exact route on an attached session.
    pub fn route_pin(
        &self,
        session_id: &str,
        action: RoutingIntentAction,
    ) -> Result<Option<RoutingRoutePin>> {
        if !self.supports(crate::ROUTE_PIN_CAPABILITY) {
            return Err(Error::new(
                ErrorKind::UnsupportedCapability,
                "This runtime does not support exact route pins.",
            ));
        }
        if !action.is_route_pin() {
            return Err(Error::new(
                ErrorKind::InvalidOption,
                "Expected a route pin action",
            ));
        }
        match self
            .request_ok(ApiRequest::RoutingIntent {
                session_id: session_id.to_string(),
                action,
            })?
            .event
        {
            ApiEvent::RoutePinStatus { pin } => Ok(pin),
            other => Err(unexpected("route_pin_status", &other)),
        }
    }

    /// The routing configuration with live usage. Needs no attached session.
    pub fn routing_view(&self) -> Result<RoutingView> {
        self.require_routing()?;
        match self.request_ok(ApiRequest::GetRoutingView)?.event {
            ApiEvent::RoutingView { view } => Ok(view),
            other => Err(unexpected("routing_view", &other)),
        }
    }

    /// Set or clear one account's capacity multiplier override, returning the
    /// updated routing view. `multiplier: None` follows the plan's multiplier.
    pub fn set_routing_multiplier(
        &self,
        account: &str,
        multiplier: Option<f64>,
    ) -> Result<RoutingView> {
        self.require_routing()?;
        match self
            .request_ok(ApiRequest::SetRoutingMultiplier {
                account: account.to_string(),
                multiplier,
            })?
            .event
        {
            ApiEvent::RoutingView { view } => Ok(view),
            other => Err(unexpected("routing_view", &other)),
        }
    }
}
