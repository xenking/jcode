//! The gate: a turn held at a reached limit until the human answers.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jcode_routing_policy::{AccountId, GateOption};
use tokio::sync::mpsc;

use super::{GateRequest, GateRoute, RoutingService, TurnInput, lock, wire_option};
use crate::protocol::{RoutingGateChoice, RoutingGateWait, ServerEvent};

/// A gate nobody answers fails the turn after this long.
const GATE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// A `wait` answer never holds a turn longer than this.
const MAX_WAIT_SECS: i64 = 12 * 3_600;
/// Slack after the reset time, so the provider has rolled the window over.
const WAIT_SLACK_SECS: i64 = 5;
const MAX_ACK_MINUTES: u32 = 24 * 60;

/// Where a gate shows up and whether anyone is still there to answer.
#[async_trait]
pub trait GateSink: Send + Sync {
    fn send(&self, event: ServerEvent);
    /// Snapshot of concrete, compatible routes. Called again on selection.
    fn routes(&self) -> Option<Vec<GateRoute>> {
        None
    }
    /// Resolves when the client that would answer is gone.
    async fn closed(&self);
}

struct Slot {
    session: String,
    answers: mpsc::UnboundedSender<RoutingGateChoice>,
}

#[derive(Default)]
pub(super) struct Registry {
    slots: Mutex<HashMap<String, Slot>>,
    seq: AtomicU64,
}

impl Registry {
    fn register<'a>(
        &'a self,
        session: String,
        sink: &'a dyn GateSink,
    ) -> (Registered<'a>, mpsc::UnboundedReceiver<RoutingGateChoice>) {
        let next = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let gate_id = format!("gate-{next}");
        let (answers, rx) = mpsc::unbounded_channel();
        lock(&self.slots).insert(gate_id.clone(), Slot { session, answers });
        (
            Registered {
                registry: self,
                gate_id,
                sink,
            },
            rx,
        )
    }

    pub(super) fn answer(&self, session: &str, gate_id: &str, choice: RoutingGateChoice) -> bool {
        lock(&self.slots)
            .get(gate_id)
            .filter(|slot| slot.session == session)
            .is_some_and(|slot| slot.answers.send(choice).is_ok())
    }
}

struct Registered<'a> {
    registry: &'a Registry,
    gate_id: String,
    sink: &'a dyn GateSink,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        lock(&self.registry.slots).remove(&self.gate_id);
        self.sink.send(ServerEvent::RoutingGateClosed {
            gate_id: self.gate_id.clone(),
        });
    }
}

enum Applied {
    /// An intent was written. Decide again.
    Decided,
    /// The human chose to redeem the offered reset grant.
    Redeem {
        account: AccountId,
        expires_at: i64,
    },
    /// The human chose to compact, then move to `account`.
    CompactSwitch {
        account: AccountId,
    },
    /// The human waits for the window to reset.
    Waiting {
        until_unix: i64,
    },
    Cancelled,
    /// Not one of the offered options. The gate stays open.
    Ignored,
}

/// What the gate's answer asks of the turn.
pub(super) enum Answer {
    /// Intents changed. Decide again.
    Decided,
    /// A login landed while the gate was open. Decide again, keeping the
    /// human's wait if they had chosen one.
    LoginsChanged { waiting: Option<RoutingGateWait> },
    /// Redeem this grant, then decide again.
    Redeem { account: AccountId, expires_at: i64 },
    /// Compact on the current account, then move to `account`.
    CompactSwitch { account: AccountId },
    Route {
        offered: super::gate_routes::OfferedRoute,
        compact: bool,
    },
}

impl RoutingService {
    /// Opens a gate and returns once the answer has been applied to the intents
    /// (decide again), the wait elapsed, or the turn must be dropped (`Err`).
    /// `logins` was marked seen before the decision behind `request`, so a
    /// login since then decides again at once. `resume` is a wait the human
    /// already chose at the gate this one replaces; it holds while the gate
    /// still offers that reset.
    pub(super) async fn ask(
        &self,
        input: &TurnInput,
        request: GateRequest,
        sink: &dyn GateSink,
        logins: &mut tokio::sync::watch::Receiver<u64>,
        resume: Option<RoutingGateWait>,
    ) -> Result<Answer, super::RouteError> {
        let (registered, mut answers) = self.gates.register(input.session_id.clone(), sink);
        let send_gate = |wait| {
            sink.send(ServerEvent::RoutingGate {
                gate_id: registered.gate_id.clone(),
                reason: request.reason.clone(),
                options: request
                    .options
                    .iter()
                    .map(|option| wire_option(option, &request.routes))
                    .collect(),
                limit: request.limit.clone(),
                wait,
            })
        };
        let mut waiting = resume.filter(|wait| {
            request.options.iter().any(|option| {
                matches!(option, GateOption::WaitUntil { resets_at } if *resets_at == wait.resets_at)
            })
        });
        let mut deadline = tokio::time::Instant::now()
            + waiting.map_or(GATE_TIMEOUT, |wait| {
                let secs = wait
                    .recheck_at
                    .saturating_sub(self.env.now())
                    .clamp(0, MAX_WAIT_SECS);
                Duration::from_secs(secs as u64)
            });
        send_gate(waiting);
        loop {
            tokio::select! {
                answer = answers.recv() => {
                    let Some(choice) = answer else {
                        return Err("routing gate closed without an answer".into());
                    };
                    if let Some((offered, compact)) = request.offered_route(&choice) {
                        return Ok(Answer::Route { offered: offered.clone(), compact });
                    }
                    match self.apply_choice(input, &request, choice) {
                        Applied::Decided => return Ok(Answer::Decided),
                        Applied::Redeem { account, expires_at } => return Ok(Answer::Redeem { account, expires_at }),
                        Applied::CompactSwitch { account } => return Ok(Answer::CompactSwitch { account }),
                        Applied::Cancelled => return Err(super::RouteError::Cancelled),
                        Applied::Ignored => {}
                        Applied::Waiting { until_unix } => {
                            let wait = *waiting.get_or_insert_with(|| {
                                let now = self.env.now();
                                let secs = until_unix.saturating_add(WAIT_SLACK_SECS).saturating_sub(now).clamp(0, MAX_WAIT_SECS);
                                deadline = tokio::time::Instant::now() + Duration::from_secs(secs as u64);
                                RoutingGateWait { resets_at: until_unix, recheck_at: now.saturating_add(secs) }
                            });
                            send_gate(Some(wait));
                        }
                    }
                }
                Ok(()) = logins.changed() => return Ok(Answer::LoginsChanged { waiting }),
                () = sink.closed() => {
                    return Err("client left while the turn waited at a routing gate".into());
                }
                () = tokio::time::sleep_until(deadline) => {
                    return if waiting.is_some() {
                        Ok(Answer::Decided)
                    } else {
                        Err("routing gate timed out without an answer".into())
                    };
                }
            }
        }
    }

    fn apply_choice(
        &self,
        input: &TurnInput,
        request: &GateRequest,
        choice: RoutingGateChoice,
    ) -> Applied {
        let now = self.env.now();
        let session = input.session_id.as_str();
        match choice {
            RoutingGateChoice::Cancel => Applied::Cancelled,
            RoutingGateChoice::SwitchModel { .. } => Applied::Ignored,
            RoutingGateChoice::Wait => request
                .options
                .iter()
                .find_map(|option| match option {
                    GateOption::WaitUntil { resets_at } => Some(*resets_at),
                    _ => None,
                })
                .map_or(Applied::Ignored, |until_unix| Applied::Waiting {
                    until_unix,
                }),
            RoutingGateChoice::Switch { account } => {
                let Some(account) = AccountId::parse(&account).filter(|account| {
                    request.options.iter().any(
                        |option| matches!(option, GateOption::Switch { account: offered, .. } if offered == account),
                    )
                }) else {
                    return Applied::Ignored;
                };
                self.write_intent(now, |state| state.set_switch(session, Some(&account), now))
            }
            RoutingGateChoice::CompactSwitch { account } => {
                let Some(account) = AccountId::parse(&account).filter(|account| {
                    request.options.iter().any(
                        |option| matches!(option, GateOption::CompactSwitch { account: offered, .. } if offered == account),
                    )
                }) else {
                    return Applied::Ignored;
                };
                match self.write_intent(now, |state| state.set_switch(session, Some(&account), now))
                {
                    Applied::Decided => Applied::CompactSwitch { account },
                    other => other,
                }
            }
            RoutingGateChoice::RedeemReset => request
                .options
                .iter()
                .find_map(|option| match option {
                    GateOption::RedeemReset {
                        account,
                        expires_at,
                    } => Some(Applied::Redeem {
                        account: account.clone(),
                        expires_at: *expires_at,
                    }),
                    _ => None,
                })
                .unwrap_or(Applied::Ignored),
            RoutingGateChoice::Ack { minutes } => {
                let Some(account) = request.options.iter().find_map(|option| match option {
                    GateOption::Ack { account } => Some(account.clone()),
                    _ => None,
                }) else {
                    return Applied::Ignored;
                };
                let minutes = i64::from(minutes.clamp(1, MAX_ACK_MINUTES));
                self.write_intent(now, |state| state.ack(&account, now + minutes * 60))
            }
        }
    }

    fn write_intent(
        &self,
        now: i64,
        mut change: impl FnMut(&mut jcode_routing_policy::state::RoutingState) + Send,
    ) -> Applied {
        match self.env.update_state(now, &mut change) {
            Ok(()) => Applied::Decided,
            Err(error) => {
                crate::logging::warn(&format!(
                    "routing: could not store the gate answer: {error}"
                ));
                Applied::Ignored
            }
        }
    }
}

impl GateRequest {
    fn offered_route(
        &self,
        choice: &RoutingGateChoice,
    ) -> Option<(&super::gate_routes::OfferedRoute, bool)> {
        let (account, compact) = match choice {
            RoutingGateChoice::SwitchModel { route_id } => {
                return self.routes.get(*route_id).map(|route| (route, false));
            }
            RoutingGateChoice::Switch { account } => (account, false),
            RoutingGateChoice::CompactSwitch { account } => (account, true),
            _ => return None,
        };
        self.options.iter().find(|option| match option {
            GateOption::Switch {
                account: offered, ..
            } => !compact && offered.as_str() == account,
            GateOption::CompactSwitch {
                account: offered, ..
            } => compact && offered.as_str() == account,
            _ => false,
        })?;
        self.routes
            .iter()
            .find(|offered| offered.route.account.as_str() == account)
            .map(|offered| (offered, compact))
    }
}
