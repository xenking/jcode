//! The daemon's routing service: per turn it builds a [`Request`], merges
//! egress availability and health into the measured [`Snapshot`], asks
//! [`decide`] and tells the caller what to do about it.
//!
//! The service never touches a session. [`RoutingService::route`] returns a
//! [`Plan`] and the caller (the server's turn path) binds the account, sends
//! the events and runs the turn. `mode = "shadow"` logs every decision and
//! returns [`Plan::Observed`], so nothing changes. `mode = "off"` returns
//! [`Plan::Inactive`] before any work, so today's behaviour stays exactly as it
//! was. A session whose provider has no routing accounts is also inactive:
//! routing never blocks a provider the policy does not describe.

mod decisions_log;
mod env;
mod gate;
mod gate_routes;
mod intents;
mod learned;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use jcode_provider_core::RouteSelection;
use jcode_routing_policy::config::RoutingMode;
use jcode_routing_policy::{
    AccountId, Availability, Decision, GateOption, Intents, Policy, Request, Role, Snapshot, decide,
};
pub use jcode_routing_policy::{CacheContext, CacheFactors, Seam};

use crate::protocol::{
    RoutingGateChoice, RoutingGateLimit, RoutingGateModelChoice, RoutingGateOption,
    RoutingGateTarget, ServerEvent,
};
use crate::usage::ResetMode;

pub use env::{DaemonEnv, RoutingEnv};
pub use gate::GateSink;
pub use gate_routes::GateRoute;
use gate_routes::{GateFacts, OfferedRoute};
use learned::Learned;

fn seam_label(seam: Seam) -> &'static str {
    match seam {
        Seam::Start => "start",
        Seam::Cold => "cold",
        Seam::Warm => "warm",
    }
}

/// What the daemon knows about the turn about to run.
#[derive(Debug, Clone)]
pub struct TurnInput {
    pub session_id: String,
    pub parent_session: Option<String>,
    pub model: String,
    /// Provider family the session runs on (`claude`, `openai`, `opencode-go`).
    /// Routing only chooses between accounts of this provider.
    pub provider: String,
    pub role: Role,
    /// The account the session runs on now.
    pub current: Option<AccountId>,
    pub seam: Seam,
    /// The prompt cache a move would leave behind. Its own `seam` is ignored:
    /// [`TurnInput::seam`] is the one source.
    pub cache: CacheContext,
}

/// The chosen account and why, for the header chip and the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub account: AccountId,
    pub reason: String,
    pub warnings: Vec<String>,
    /// A better account a warm session will move to at its next cold seam.
    pub pending: Option<AccountId>,
    /// Another account could take this turn if `account` hit a limit, so the
    /// provider should hand a limit to routing at once instead of retrying.
    pub alternative: bool,
}

impl Outcome {
    pub fn event(&self) -> ServerEvent {
        ServerEvent::RoutingDecision {
            account: self.account.to_string(),
            reason: self.reason.clone(),
            warnings: self.warnings.clone(),
            pending: self.pending.as_ref().map(ToString::to_string),
        }
    }
}

/// A limit was reached and a human decides. Only interactive sessions get one.
#[derive(Debug, Clone, PartialEq)]
pub struct GateRequest {
    pub reason: String,
    pub options: Vec<GateOption>,
    account: Option<AccountId>,
    limit: Option<RoutingGateLimit>,
    routes: Vec<gate_routes::OfferedRoute>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteError {
    Cancelled,
    Blocked(String),
}

impl std::fmt::Display for RouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("turn cancelled at the routing gate"),
            Self::Blocked(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for RouteError {}

impl From<String> for RouteError {
    fn from(reason: String) -> Self {
        Self::Blocked(reason)
    }
}

impl From<&str> for RouteError {
    fn from(reason: &str) -> Self {
        Self::Blocked(reason.to_owned())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    /// Routing has nothing to say: mode off, or no routing account for this
    /// session's provider and model.
    Inactive,
    /// Shadow mode logged the decision and changed nothing.
    Observed,
    /// Run the turn on the current account.
    Stay(Outcome),
    /// Bind `outcome.account` first, then run the turn.
    Move(Outcome),
    /// Compact on the current account while its cache is warm, then bind
    /// `outcome.account` and run the turn with the smaller context.
    CompactThenMove(Outcome),
    /// Apply the exact model and credential selected by the user at the gate.
    GateSwitch {
        outcome: Outcome,
        selection: RouteSelection,
        compact: bool,
    },
    /// Redeem the reset grant on `account`, then decide again.
    /// [`RoutingService::route`] resolves this itself.
    Redeem {
        account: AccountId,
        expires_at: i64,
        reason: String,
    },
    /// Ask the human. [`RoutingService::route`] resolves this itself.
    Gate(GateRequest),
    /// Fail the turn with this reason. Do not retry elsewhere.
    Block { reason: String },
}

/// Gates reopened after a re-decision before the turn is given up.
const MAX_GATE_ROUNDS: usize = 4;

pub struct RoutingService {
    env: Arc<dyn RoutingEnv>,
    learned: Mutex<Option<Learned>>,
    gates: gate::Registry,
    warmed: tokio::sync::OnceCell<()>,
    /// Reset grants already claimed once, by account and expiry. A failed or
    /// uncertain claim is never retried into a second grant.
    claimed: Mutex<HashSet<(AccountId, i64)>>,
    /// The account each session last ran on.
    sessions: Mutex<HashMap<String, AccountId>>,
    /// Bumped when a login lands, so open gates decide again.
    logins: tokio::sync::watch::Sender<u64>,
    /// Logins before this, with no record of being acted on, are old news.
    started: i64,
}

static GLOBAL: OnceLock<RoutingService> = OnceLock::new();

/// The daemon's service, wired to the real config, meters and egress.
pub fn global() -> &'static RoutingService {
    GLOBAL.get_or_init(|| RoutingService::new(Arc::new(DaemonEnv)))
}

/// The account family two ids share when they name the same provider.
fn family(provider: &str) -> &str {
    match provider {
        "anthropic" => "claude",
        other => other,
    }
}

struct Active {
    mode: RoutingMode,
    /// Only the accounts of the session's provider.
    policy: Policy,
}

struct Evaluation {
    decision: Decision,
    intents: Intents,
    snapshot: Snapshot,
    /// The account the parent session last ran on.
    parent: Option<AccountId>,
}

impl RoutingService {
    pub fn new(env: Arc<dyn RoutingEnv>) -> Self {
        Self {
            learned: Mutex::new(None),
            gates: gate::Registry::default(),
            warmed: tokio::sync::OnceCell::new(),
            claimed: Mutex::new(HashSet::new()),
            sessions: Mutex::new(HashMap::new()),
            started: env.now(),
            logins: tokio::sync::watch::Sender::new(0),
            env,
        }
    }

    fn learned(&self) -> LearnedGuard<'_> {
        let mut guard = self
            .learned
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none() {
            let mut learned = Learned::load(self.env.home().as_deref());
            self.apply_saved_logins(&mut learned);
            *guard = Some(learned);
        }
        LearnedGuard(guard)
    }

    /// Acts on saved logins not acted on yet, including those made while the
    /// daemon was stopped. Returns what [`Learned::apply_logins`] returns.
    fn apply_saved_logins(&self, learned: &mut Learned) -> (bool, bool) {
        let routed: Vec<AccountId> = self
            .configured()
            .map(|active| active.policy.accounts.into_iter().map(|a| a.id).collect())
            .unwrap_or_default();
        let logins = self.env.logins();
        learned.apply_logins(routed, self.started, |account| {
            logins.get(account.as_str()).copied()
        })
    }

    fn flush(&self, now: i64) {
        let pending = self.learned().take_save(self.env.home().as_deref(), now);
        if let Some((path, bytes)) = pending {
            learned::write(&path, &bytes);
        }
    }

    /// The configured mode and the policy narrowed to this session's provider,
    /// or `None` when routing must stay out of the way.
    fn active(&self, provider: &str, model: &str) -> Option<Active> {
        let mut active = self.configured()?;
        active
            .policy
            .accounts
            .retain(|account| family(account.id.provider()) == family(provider));
        active
            .policy
            .accounts
            .iter()
            .any(|account| account.serves(model))
            .then_some(active)
    }

    fn configured(&self) -> Option<Active> {
        Self::configured_from(self.env.routing())
    }

    fn configured_from(
        (routing, egress): (
            jcode_routing_policy::config::RoutingConfig,
            BTreeMap<String, jcode_routing_policy::config::EgressConfig>,
        ),
    ) -> Option<Active> {
        if routing.mode == RoutingMode::Off {
            return None;
        }
        let policy = match Policy::from_config(&routing, &egress) {
            Ok(policy) => policy,
            Err(errors) => {
                crate::logging::warn(&format!(
                    "routing: ignoring invalid [routing] config ({} problems), first: {}",
                    errors.len(),
                    errors.first().map_or("", |error| error.0.as_str())
                ));
                return None;
            }
        };
        Some(Active {
            mode: routing.mode,
            policy,
        })
    }

    /// Whether routing owns account choice for this provider and model, so the
    /// pool rotation must stay out of the way. False in `off` and `shadow`.
    pub fn applies(&self, provider: &str, model: &str) -> bool {
        self.active(provider, model)
            .is_some_and(|active| active.mode == RoutingMode::Auto)
    }

    /// Check the named route without consulting automatic routing mode or ranking other accounts.
    pub async fn admit_exact_pin(
        &self,
        account: &AccountId,
        model: &str,
        role: Role,
        default_kind: jcode_routing_policy::config::AccountKind,
    ) -> anyhow::Result<()> {
        let (routing, egress) = self.env.routing();
        let mut policy = Policy::from_config(&routing, &egress).map_err(|problems| {
            let reason = problems
                .first()
                .map_or("unknown problem", |error| error.0.as_str());
            anyhow::anyhow!("Invalid routing policy: {reason}")
        })?;
        policy.accounts.retain(|candidate| candidate.id == *account);
        if !policy.accounts.is_empty() {
            self.warm().await;
        } else {
            use jcode_routing_policy::config::OnLimit;
            policy.accounts.push(jcode_routing_policy::Account {
                id: account.clone(),
                kind: default_kind,
                priority: jcode_routing_policy::Priority::Flat(1),
                models: Vec::new(),
                egress: None,
                on_limit: OnLimit::Block,
                weight: 1.0,
                multiplier: 1.0,
            });
        }
        let now = self.env.now();
        let intents = self.env.state().intents(None, None, Some(account), now);
        let snapshot = self.gate_snapshot(&policy, now).await;
        let class = jcode_routing_meters::model_class(model);
        jcode_routing_policy::admit_exact_pin(
            &policy,
            &snapshot,
            &intents,
            Request {
                model,
                model_class: class.as_deref(),
                role,
                current: Some(account),
                ..Request::default()
            },
            account,
            now,
        )
        .map_err(anyhow::Error::msg)
    }

    async fn snapshot(&self, policy: &Policy, now: i64) -> Snapshot {
        self.merge_availability(policy, now, self.env.snapshot(policy, now))
            .await
    }

    async fn merge_availability(
        &self,
        policy: &Policy,
        now: i64,
        mut snapshot: Snapshot,
    ) -> Snapshot {
        let mut egress = Vec::new();
        for account in &policy.accounts {
            egress.push((account.id.clone(), self.env.availability(&account.id).await));
        }
        {
            let learned = self.learned();
            for (id, egress) in egress {
                let availability = if egress == Availability::Ready {
                    learned.availability(&id, now)
                } else {
                    egress
                };
                snapshot.accounts.entry(id).or_default().availability = availability;
            }
        }
        {
            let claimed = lock(&self.claimed);
            for (id, state) in &mut snapshot.accounts {
                state
                    .grants
                    .retain(|grant| !claimed.contains(&(id.clone(), grant.expires_at)));
            }
        }
        self.flush(now);
        snapshot
    }

    async fn evaluate(&self, active: &Active, input: &TurnInput, now: i64) -> Evaluation {
        let state = self.env.state();
        let intents = state.intents(
            Some(&input.session_id),
            input.parent_session.as_deref(),
            input.current.as_ref(),
            now,
        );
        let snapshot = self.snapshot(&active.policy, now).await;
        let parent = input
            .parent_session
            .as_deref()
            .and_then(|parent| lock(&self.sessions).get(parent).cloned());
        let decision = decide_with(
            &active.policy,
            &snapshot,
            &intents,
            input,
            parent.as_ref(),
            now,
        );
        Evaluation {
            decision,
            intents,
            snapshot,
            parent,
        }
    }

    /// One decision for the turn. A gate or a redemption in the result is for
    /// the caller to resolve with [`RoutingService::route`].
    pub async fn plan(&self, input: &TurnInput) -> Plan {
        self.plan_with_catalog(input, None).await
    }

    async fn plan_with_catalog(&self, input: &TurnInput, sink: Option<&dyn GateSink>) -> Plan {
        let Some(mut active) = self.active(&input.provider, &input.model) else {
            return Plan::Inactive;
        };
        if let Some(current) = &input.current
            && family(current.provider()) == family(&input.provider)
            && !active.policy.accounts.iter().any(|a| &a.id == current)
        {
            return Plan::Inactive;
        }
        self.warm().await;
        let now = self.env.now();
        let mut evaluation = self.evaluate(&active, input, now).await;
        let auto = active.mode == RoutingMode::Auto;
        // The policy's model globs are necessary, not proof that a saved
        // account is entitled to the actual model. Read the catalog only if
        // we would change credentials, not on every warm session turn.
        if auto
            && let Decision::Use { account, .. } | Decision::CompactThenMove { account, .. } =
                &evaluation.decision
            && input.current.as_ref() != Some(account)
            && let Some(routes) = sink.and_then(GateSink::routes)
        {
            let eligible = |id: &AccountId| {
                input.current.as_ref() == Some(id)
                    || routes
                        .iter()
                        .any(|route| route.account == *id && route.selection.model == input.model)
            };
            if !eligible(account) {
                if evaluation
                    .intents
                    .pin
                    .as_ref()
                    .is_some_and(|pin| !eligible(pin))
                {
                    return Plan::Block {
                        reason: "pinned account has no available route for this turn".into(),
                    };
                }
                active
                    .policy
                    .accounts
                    .retain(|account| eligible(&account.id));
                evaluation.decision = decide_with(
                    &active.policy,
                    &evaluation.snapshot,
                    &evaluation.intents,
                    input,
                    evaluation.parent.as_ref(),
                    now,
                );
            }
        }
        let outcome = |account: &AccountId, reason: &str, warnings: &[String]| Outcome {
            account: account.clone(),
            reason: reason.to_string(),
            warnings: warnings.to_vec(),
            pending: None,
            alternative: self.alternative_exists(&active, input, &evaluation, account, now),
        };
        let plan = match &evaluation.decision {
            Decision::Use {
                account,
                reason,
                warnings,
                pending,
            } => {
                let outcome = Outcome {
                    pending: pending.clone(),
                    ..outcome(account, reason, warnings)
                };
                if input.current.as_ref() == Some(account) {
                    Plan::Stay(outcome)
                } else {
                    Plan::Move(outcome)
                }
            }
            Decision::CompactThenMove {
                account,
                reason,
                warnings,
            } => Plan::CompactThenMove(outcome(account, reason, warnings)),
            Decision::Redeem {
                account,
                expires_at,
                reason,
            } => Plan::Redeem {
                account: account.clone(),
                expires_at: *expires_at,
                reason: reason.clone(),
            },
            Decision::Gate {
                account,
                reason,
                options,
                limit_reading,
            } => Plan::Gate(GateRequest {
                reason: reason.clone(),
                options: options.clone(),
                account: account.clone(),
                limit: account.as_ref().map(|account| {
                    let reading = limit_reading.as_ref();
                    let percent = reading.and_then(|reading| reading.percent);
                    // A provider refusal (HTTP 429) names no window of its
                    // own. Show what the meters last measured for this exact
                    // account and model instead, never a guessed figure.
                    let measured = reading.is_none().then(|| {
                        measured_for_model(
                            &evaluation.snapshot,
                            account,
                            jcode_routing_meters::model_class(&input.model).as_deref(),
                            now,
                        )
                    });
                    let measured = measured.flatten();
                    RoutingGateLimit {
                        account: account.to_string(),
                        model: input.model.clone(),
                        provider: account.provider().into(),
                        window: reading
                            .map(|reading| reading.window.to_string())
                            .or_else(|| measured.as_ref().map(|(window, _)| window.clone())),
                        used_percent: percent
                            .map(|(used, _)| used)
                            .or_else(|| measured.as_ref().map(|(_, used)| *used)),
                        // The ceiling is the policy's; a measurement has none.
                        threshold_percent: percent.map(|(_, threshold)| threshold),
                    }
                }),
                routes: Vec::new(),
            }),
            Decision::Block { reason } => Plan::Block {
                reason: reason.clone(),
            },
        };
        self.remember(input, &plan);
        self.record(&active, input, &plan, now);
        if auto { plan } else { Plan::Observed }
    }

    /// Keeps the account a session runs on, for its children's first turn.
    fn remember(&self, input: &TurnInput, plan: &Plan) {
        let account = match plan {
            Plan::Stay(outcome)
            | Plan::Move(outcome)
            | Plan::CompactThenMove(outcome)
            | Plan::GateSwitch { outcome, .. } => &outcome.account,
            _ => return,
        };
        lock(&self.sessions).insert(input.session_id.clone(), account.clone());
    }

    /// Whether the policy would pick another account for this turn if
    /// `serving` hit a limit. Pins and holds still count: a pinned session has
    /// nowhere to go, so its provider keeps its own retries.
    fn alternative_exists(
        &self,
        active: &Active,
        input: &TurnInput,
        evaluation: &Evaluation,
        serving: &AccountId,
        now: i64,
    ) -> bool {
        let mut snapshot = evaluation.snapshot.clone();
        snapshot
            .accounts
            .entry(serving.clone())
            .or_default()
            .availability = Availability::Evicted { until: now + 3600 };
        matches!(
            decide_with(
                &active.policy,
                &snapshot,
                &evaluation.intents,
                input,
                evaluation.parent.as_ref(),
                now,
            ),
            Decision::Use { account, .. } | Decision::CompactThenMove { account, .. }
                if &account != serving
        )
    }

    /// Decides, resolving gates with the human through `sink` and redeeming
    /// reset grants, until the turn can run or must fail. `Err` carries the
    /// reason to fail the turn with.
    pub async fn route(&self, input: &TurnInput, sink: &dyn GateSink) -> Result<Plan, RouteError> {
        let mut rounds = 0;
        let mut resume = None;
        let mut logins = self.logins.subscribe();
        while rounds < MAX_GATE_ROUNDS {
            rounds += 1;
            let resume_now = resume.take();
            logins.borrow_and_update();
            match self.plan_with_catalog(input, Some(sink)).await {
                Plan::Gate(mut request) => {
                    if let Some(routes) = sink.routes() {
                        self.add_gate_routes(input, &mut request, routes).await;
                    }
                    if request.options.is_empty() {
                        return Err(self.block_reason(input, request.reason).into());
                    }
                    match self
                        .ask(input, request, sink, &mut logins, resume_now)
                        .await?
                    {
                        gate::Answer::Decided => {}
                        gate::Answer::LoginsChanged { waiting } => {
                            rounds -= 1;
                            resume = waiting;
                        }
                        gate::Answer::Redeem {
                            account,
                            expires_at,
                        } => {
                            self.redeem(&account, expires_at, ResetMode::AtWall).await;
                        }
                        gate::Answer::CompactSwitch { account } => {
                            return Ok(Plan::CompactThenMove(Outcome {
                                account: account.clone(),
                                reason: format!(
                                    "compacting, then switching to {account}, chosen at the gate"
                                ),
                                warnings: Vec::new(),
                                pending: None,
                                alternative: true,
                            }));
                        }
                        gate::Answer::Route { offered, compact } => {
                            let Some(route) =
                                self.revalidate_gate_route(input, &offered, sink).await
                            else {
                                continue;
                            };
                            let outcome = Outcome {
                                reason: format!(
                                    "switching to {} on {}, chosen at the gate",
                                    route.selection.model, route.account
                                ),
                                account: route.account,
                                warnings: Vec::new(),
                                pending: None,
                                alternative: false,
                            };
                            return Ok(Plan::GateSwitch {
                                outcome,
                                selection: route.selection,
                                compact,
                            });
                        }
                    }
                }
                Plan::Redeem {
                    account,
                    expires_at,
                    ..
                } => {
                    self.redeem(&account, expires_at, ResetMode::AtWall).await;
                }
                Plan::Block { reason } => return Err(self.block_reason(input, reason).into()),
                other => return Ok(other),
            }
        }
        Err("routing gate was answered but the limit is still reached".into())
    }

    async fn add_gate_routes(
        &self,
        input: &TurnInput,
        gate: &mut GateRequest,
        routes: Vec<GateRoute>,
    ) {
        let Some(mut active) = Self::configured_from(self.env.fresh_routing())
            .filter(|active| active.mode == RoutingMode::Auto)
        else {
            gate.options.clear();
            return;
        };
        active
            .policy
            .accounts
            .retain(|account| routes.iter().any(|route| route.account == account.id));
        let now = self.env.now();
        let snapshot = self.gate_snapshot(&active.policy, now).await;
        let intents = self.gate_intents(input, now);
        gate_routes::offer_routes(
            gate,
            routes,
            |route| {
                route.selection.model == input.model
                    && family(route.account.provider()) == family(&input.provider)
            },
            GateFacts {
                policy: &active.policy,
                snapshot: &snapshot,
                intents: &intents,
                request: request(input, None, None),
                now,
            },
        );
    }

    async fn revalidate_gate_route(
        &self,
        input: &TurnInput,
        offered: &OfferedRoute,
        sink: &dyn GateSink,
    ) -> Option<GateRoute> {
        let route = offered.find_latest(sink.routes()?)?;
        let mut active = Self::configured_from(self.env.fresh_routing())
            .filter(|active| active.mode == RoutingMode::Auto)?;
        active
            .policy
            .accounts
            .retain(|account| account.id == route.account);
        if !self.env.refresh_gate_account(&route.account).await {
            return None;
        }
        let now = self.env.now();
        let snapshot = self.gate_snapshot(&active.policy, now).await;
        let intents = self.gate_intents(input, now);
        offered
            .still_eligible(
                &route,
                &GateFacts {
                    policy: &active.policy,
                    snapshot: &snapshot,
                    intents: &intents,
                    request: request(input, None, None),
                    now,
                },
            )
            .then_some(route)
    }

    fn gate_intents(&self, input: &TurnInput, now: i64) -> Intents {
        self.env.state().intents(
            Some(&input.session_id),
            input.parent_session.as_deref(),
            input.current.as_ref(),
            now,
        )
    }

    async fn gate_snapshot(&self, policy: &Policy, now: i64) -> Snapshot {
        self.merge_availability(policy, now, self.env.fresh_snapshot(policy, now))
            .await
    }

    fn block_reason(&self, input: &TurnInput, mut reason: String) -> String {
        if let Some(account) = &input.current
            && let Some(window) = self.learned().evicted_quota_window(account, self.env.now())
        {
            use std::fmt::Write;
            if window == "unknown" {
                let _ = write!(reason, ": {account} usage limit reached");
            } else {
                let _ = write!(reason, ": {account} {window} usage limit reached");
            }
        }
        reason
    }

    /// Remember the user's explicit choice only after the daemon bound it.
    pub fn commit_gate_switch(&self, session: &str, outcome: &Outcome) -> anyhow::Result<()> {
        let now = self.env.now();
        self.env.update_state(now, &mut |state| {
            state.set_switch(session, Some(&outcome.account), now)
        })?;
        lock(&self.sessions).insert(session.to_string(), outcome.account.clone());
        Ok(())
    }

    /// Claims the grant on `account` that lapses at `expires_at` once. Whatever
    /// the outcome, that grant is never claimed again by this daemon, and the
    /// redemption code's own cross-agent lock and receipt guard other agents.
    async fn redeem(&self, account: &AccountId, expires_at: i64, mode: ResetMode) -> bool {
        if !lock(&self.claimed).insert((account.clone(), expires_at)) {
            return false;
        }
        let restored = match self.env.redeem(account, mode).await {
            Ok(restored) => restored,
            Err(error) => {
                crate::logging::warn(&format!(
                    "routing: reset on {account} not confirmed, not retrying: {error:#}"
                ));
                false
            }
        };
        crate::logging::info(&format!(
            "routing: {} reset on {account} expiring at {expires_at}: {}",
            match mode {
                ResetMode::AtWall => "wall",
                ResetMode::Expiring { .. } => "sweep",
            },
            if restored { "restored" } else { "not restored" }
        ));
        restored
    }

    /// Rule 5: redeem every grant due within ten minutes whose window has used
    /// quota to restore. Runs on the daemon's meter refresh in `auto` mode.
    pub async fn sweep(&self) {
        let (routing, egress) = self.env.routing();
        if routing.mode != RoutingMode::Auto {
            return;
        }
        let Ok(policy) = Policy::from_config(&routing, &egress) else {
            return;
        };
        let now = self.env.now();
        let snapshot = self.snapshot(&policy, now).await;
        for due in jcode_routing_policy::sweep(&policy, &snapshot, now) {
            self.redeem(
                &due.account,
                due.grant.expires_at,
                ResetMode::Expiring {
                    within_secs: jcode_routing_policy::SWEEP_BEFORE_EXPIRY_SECS,
                },
            )
            .await;
        }
    }

    /// The first call of a daemon's life fetches the meters once, so the first
    /// turn does not decide on an empty snapshot.
    async fn warm(&self) {
        self.warmed
            .get_or_init(|| async {
                let cache = crate::config::config().cache.retired_keys();
                for note in self.env.routing().0.retired_keys().into_iter().chain(cache) {
                    crate::logging::warn(&format!("routing: {note}"));
                }
                self.env.warm().await;
            })
            .await;
    }

    fn record(&self, active: &Active, input: &TurnInput, plan: &Plan, now: i64) {
        let (decision, account, reason, warnings, pending): (
            _,
            Option<&AccountId>,
            &str,
            &[String],
            _,
        ) = match plan {
            Plan::Stay(outcome) if outcome.pending.is_some() => (
                "pending",
                Some(&outcome.account),
                outcome.reason.as_str(),
                outcome.warnings.as_slice(),
                outcome.pending.as_ref(),
            ),
            Plan::Stay(outcome) => (
                "stay",
                Some(&outcome.account),
                outcome.reason.as_str(),
                outcome.warnings.as_slice(),
                None,
            ),
            Plan::Move(outcome) | Plan::GateSwitch { outcome, .. } => (
                "move",
                Some(&outcome.account),
                outcome.reason.as_str(),
                outcome.warnings.as_slice(),
                None,
            ),
            Plan::Gate(request) => ("gate", None, request.reason.as_str(), &[][..], None),
            Plan::CompactThenMove(outcome) => (
                "compact",
                Some(&outcome.account),
                outcome.reason.as_str(),
                outcome.warnings.as_slice(),
                None,
            ),
            Plan::Redeem {
                account, reason, ..
            } => ("redeem", Some(account), reason.as_str(), &[][..], None),
            Plan::Block { reason } => ("block", None, reason.as_str(), &[][..], None),
            Plan::Inactive | Plan::Observed => return,
        };
        let auto = active.mode == RoutingMode::Auto;
        let account_text = account.map(AccountId::as_str);
        let pending_text = pending.map(AccountId::as_str);
        let current = input.current.as_ref().map(AccountId::as_str);
        crate::logging::info(&format!(
            "routing[{}]: session={} model={} current={} {decision} {} ({reason})",
            if auto { "auto" } else { "shadow" },
            input.session_id,
            input.model,
            current.unwrap_or("-"),
            account_text.or(pending_text).unwrap_or("-"),
        ));
        decisions_log::append(
            self.env.home().as_deref(),
            &decisions_log::Entry {
                at: now,
                time: chrono::DateTime::from_timestamp(now, 0)
                    .map(|time| time.to_rfc3339())
                    .unwrap_or_default(),
                mode: if auto { "auto" } else { "shadow" },
                session: &input.session_id,
                model: &input.model,
                role: role_label(input.role),
                seam: seam_label(input.seam),
                current,
                decision,
                account: account_text,
                reason,
                warnings,
                pending: pending_text,
                applied: auto && matches!(decision, "move"),
            },
        );
    }

    /// Saved logins may have changed. Every account that signed in again since
    /// its latest failure loses its eviction and failure streak. Open gates
    /// decide again only when that happened or a routed account signed in
    /// after the login last acted on, so a repeated notice or an account
    /// switch leaves them alone.
    pub fn logins_changed(&self) {
        let (forgiven, signed_in) = self.apply_saved_logins(&mut self.learned());
        self.flush(self.env.now());
        if forgiven || signed_in {
            self.logins.send_modify(|generation| *generation += 1);
        }
    }

    /// A turn on `account` finished without a provider error.
    pub fn record_success(&self, account: &AccountId) {
        self.learned().on_success(account);
    }

    /// A turn on `account` failed with a limit or credential error. A
    /// definitive exhaustion evicts the account at once, anything else counts
    /// toward `evict_after`. Returns the availability now recorded.
    pub fn record_failure(&self, account: &AccountId, message: &str) -> Availability {
        let definitive = jcode_provider_core::is_exhausted_account_limit(message, None);
        // Persist only the normalized time window, never raw provider errors.
        let quota = definitive
            .then(|| jcode_provider_core::failover::usage_limit_details(message))
            .flatten();
        let (routing, egress) = self.env.routing();
        let (evict_after, evict_for) = match Policy::from_config(&routing, &egress) {
            Ok(policy) => (policy.evict_after, policy.evict_for_secs),
            Err(_) => (routing.evict_after, 1_800),
        };
        let now = self.env.now();
        let availability = self.learned().on_failure(
            account,
            now,
            if definitive { 1 } else { evict_after },
            evict_for,
            quota.as_ref().map(|quota| quota.window),
        );
        self.flush(now);
        availability
    }
}

/// The window and percent the meters last measured for `account` on a model of
/// `class`: the fullest unexpired percent window that belongs to that class
/// alone. A window of the whole account says nothing about this model, and no
/// such measurement is no answer.
fn measured_for_model(
    snapshot: &Snapshot,
    account: &AccountId,
    class: Option<&str>,
    now: i64,
) -> Option<(String, f64)> {
    let class = class?;
    snapshot
        .accounts
        .get(account)?
        .readings
        .iter()
        .filter(|reading| reading.unit == jcode_routing_policy::config::Unit::Percent)
        .filter(|reading| reading.model_class.as_deref() == Some(class))
        .filter(|reading| reading.resets_at.is_none_or(|reset| reset > now))
        .max_by(|left, right| left.used.total_cmp(&right.used))
        .map(|reading| (reading.window.to_string(), reading.used))
}

fn decide_with(
    policy: &Policy,
    snapshot: &Snapshot,
    intents: &Intents,
    input: &TurnInput,
    parent: Option<&AccountId>,
    now: i64,
) -> Decision {
    let class = jcode_routing_meters::model_class(&input.model);
    decide(
        policy,
        snapshot,
        intents,
        request(input, class.as_deref(), parent),
        now,
    )
}

fn request<'a>(
    input: &'a TurnInput,
    class: Option<&'a str>,
    parent: Option<&'a AccountId>,
) -> Request<'a> {
    Request {
        model: &input.model,
        model_class: class,
        role: input.role,
        current: input.current.as_ref(),
        parent,
        cache: CacheContext {
            seam: input.seam,
            ..input.cache
        },
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn role_label(role: Role) -> &'static str {
    match role {
        Role::Interactive => "interactive",
        Role::Subagent => "subagent",
        Role::Headless => "headless",
    }
}

fn wire_option(option: &GateOption, targets: &[OfferedRoute]) -> RoutingGateOption {
    let target = |id: &AccountId, include_choices: bool| {
        targets
            .iter()
            .find(|offered| &offered.route.account == id)
            .map(|offered| RoutingGateTarget {
                model: offered.route.selection.model.clone(),
                provider: offered.route.selection.provider_label.clone(),
                paid: offered.paid(),
                model_choices: if include_choices {
                    targets
                        .iter()
                        .enumerate()
                        .filter(|(_, offer)| &offer.route.account == id)
                        .map(|(route_id, offer)| RoutingGateModelChoice {
                            route_id,
                            model: offer.route.selection.model.clone(),
                            provider: offer.route.selection.provider_label.clone(),
                            api_method: offer.route.selection.api_method.clone(),
                            paid: offer.paid(),
                        })
                        .collect()
                } else {
                    Vec::new()
                },
            })
    };
    match option {
        GateOption::Switch { account, detail } => RoutingGateOption::Switch {
            account: account.to_string(),
            detail: detail.clone(),
            target: target(account, true),
        },
        GateOption::CompactSwitch { account, detail } => RoutingGateOption::CompactSwitch {
            account: account.to_string(),
            detail: detail.clone(),
            target: target(account, false),
        },
        GateOption::RedeemReset {
            account,
            expires_at,
        } => RoutingGateOption::RedeemReset {
            account: account.to_string(),
            expires_at: *expires_at,
        },
        GateOption::WaitUntil { resets_at } => RoutingGateOption::WaitUntil {
            resets_at: *resets_at,
        },
        GateOption::Ack { account } => RoutingGateOption::Ack {
            account: account.to_string(),
        },
    }
}

struct LearnedGuard<'a>(MutexGuard<'a, Option<Learned>>);

impl std::ops::Deref for LearnedGuard<'_> {
    type Target = Learned;
    fn deref(&self) -> &Learned {
        self.0.as_ref().expect("learned state is loaded on access")
    }
}

impl std::ops::DerefMut for LearnedGuard<'_> {
    fn deref_mut(&mut self) -> &mut Learned {
        self.0.as_mut().expect("learned state is loaded on access")
    }
}

impl RoutingService {
    /// The gate answer from a client. False when no such gate waits for that
    /// session.
    pub fn answer_gate(&self, session: &str, gate_id: &str, choice: RoutingGateChoice) -> bool {
        self.gates.answer(session, gate_id, choice)
    }
}
