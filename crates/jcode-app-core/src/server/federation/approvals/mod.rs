//! Remote approvals: a seat on W raises a card, R's local owner UI answers it,
//! and W redeems the single-use decision for exactly the card it journaled.

mod card;
pub(super) mod fixture;
mod interactive;
mod outbox;
mod reaper;
mod store;
use reaper::reaper_forever;

#[cfg(test)]
mod tests;

/// The approval operation a command carries, if any.
pub(super) fn split(command: &Command) -> Option<ApprovalOperation> {
    match &command.body {
        Operation::Approval(action) => Some(action.clone()),
        _ => None,
    }
}

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use jcode_federation_types::{
    Command, DaemonId, Digest, Hello, MessageId, OpId, Operation, Receipt, Refusal, RefusalKind,
    Reply, Request, SeatId,
    approval::{
        ApprovalDecision, ApprovalId, ApprovalOperation, ApprovalReceipt, ApprovalReport,
        ApprovalResult, OwnerDecision, ReportedOutcome, RequestApproval,
    },
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::{Links, budget, request::Outbox};
pub(crate) use interactive::{
    raise_remote_approval, restored_remote_approval, withdraw_remote_approval,
};
use store::Store;

/// The attempt generation of a fixture-bound seat until F4d supplies real
/// attempts. A decision must name the same value the journal holds.
pub(crate) const DEFAULT_ATTEMPT: u64 = 1;

static INSTANCES: LazyLock<Mutex<HashMap<PathBuf, Arc<Approvals>>>> = LazyLock::new(Mutex::default);

/// Why a remote approval ended without an owner's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalRefusal {
    Withdrawn(String),
    TimedOut,
    Refused(String),
    Invalid(String),
}

impl std::fmt::Display for ApprovalRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Withdrawn(reason) => write!(f, "the card was withdrawn: {reason}"),
            Self::TimedOut => f.write_str("the approval card timed out on the coordinator"),
            Self::Refused(reason) => write!(f, "the approval was refused: {reason}"),
            Self::Invalid(reason) => write!(f, "the approval answer was invalid: {reason}"),
        }
    }
}

impl std::error::Error for ApprovalRefusal {}

#[derive(Debug, Clone, Copy)]
pub(crate) struct RemoteRoute {
    pub(crate) peer: DaemonId,
    pub(crate) seat: SeatId,
    pub(crate) attempt: u64,
}

/// A parked approval on W; the receiver resolves when the single-use decision
/// arrives from R or R refuses the card.
pub(crate) struct Raised {
    pub(crate) approval: ApprovalId,
    #[allow(dead_code)]
    pub(crate) digest: Digest,
    pub(crate) answer: oneshot::Receiver<Result<OwnerDecision, ApprovalRefusal>>,
}

pub(super) struct Approvals {
    home: PathBuf,
    store: Store,
    outbox: Outbox,
    waiters: Mutex<HashMap<ApprovalId, oneshot::Sender<Result<OwnerDecision, ApprovalRefusal>>>>,
    /// Remote cards open on this daemon, keyed by approval.
    cards: Mutex<HashMap<ApprovalId, String>>,
    reach: Mutex<HashMap<ApprovalId, bool>>,
    reach_probe: AtomicBool,
    this: std::sync::OnceLock<Weak<Approvals>>,
}

impl Approvals {
    pub(super) fn start(home: &Path, outbox: Outbox) -> Result<Arc<Self>> {
        Self::start_inner(home, outbox, true)
    }

    #[cfg(test)]
    pub(super) fn start_isolated(home: &Path, outbox: Outbox) -> Result<Arc<Self>> {
        Self::start_inner(home, outbox, false)
    }

    fn start_inner(home: &Path, outbox: Outbox, register: bool) -> Result<Arc<Self>> {
        let store = Store::new(home);
        if store.exists()? {
            store.initialize()?;
        }
        let approvals = Arc::new(Self {
            home: home.to_path_buf(),
            store,
            outbox,
            waiters: Mutex::default(),
            cards: Mutex::default(),
            reach: Mutex::default(),
            reach_probe: AtomicBool::new(true),
            this: std::sync::OnceLock::new(),
        });
        if approvals.this.set(Arc::downgrade(&approvals)).is_err() {
            crate::logging::warn("federation approvals instance marker was already set");
        }
        if register {
            INSTANCES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(home.to_path_buf(), Arc::clone(&approvals));
        }
        tokio::spawn(outbox::deliver_forever(Arc::downgrade(&approvals)));
        tokio::spawn(reaper_forever(Arc::downgrade(&approvals)));
        if approvals.store.exists()? {
            approvals.reopen_pending_cards();
        }
        Ok(approvals)
    }

    #[cfg(test)]
    pub(super) fn disable_probe(&self) {
        self.reach_probe.store(false, Ordering::SeqCst);
    }

    fn reopen_pending_cards(&self) {
        let rows = (|| -> Result<Vec<(String, String, String)>> {
            let db = self.store.connect()?;
            let mut query =
                db.prepare("SELECT approval,peer,request FROM pending WHERE status='pending'")?;
            query
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into)
        })();
        match rows {
            Ok(rows) => {
                for (approval, peer, request) in rows {
                    let Ok(approval) = approval.parse::<OpId>().map(ApprovalId) else {
                        continue;
                    };
                    let Ok(peer) = peer.parse::<DaemonId>() else {
                        continue;
                    };
                    match serde_json::from_str::<RequestApproval>(&request) {
                        Ok(request) => self.show_card(approval, peer, request),
                        Err(error) => crate::logging::warn(&format!(
                            "federation approval {approval} card is unreadable: {error}"
                        )),
                    }
                }
            }
            Err(error) => crate::logging::warn(&format!(
                "federation approval cards failed to load: {error:#}"
            )),
        }
    }

    #[cfg(test)]
    pub(super) fn handle_command(&self, peer: DaemonId, command: Command) -> Reply {
        match split(&command) {
            Some(action) => self.command(peer, command, action),
            None => Reply::Refused(Refusal::new(RefusalKind::Unsupported, "not an approval")),
        }
    }

    pub(super) fn receipt(&self, peer: DaemonId, op: OpId) -> Result<Option<ApprovalReceipt>> {
        if !self.store.exists()? {
            return Ok(None);
        }
        store::receipt(&self.store.connect()?, peer, op)
    }

    pub(super) fn command(
        &self,
        peer: DaemonId,
        command: Command,
        action: ApprovalOperation,
    ) -> Reply {
        let op = command.op;
        let payload = match command.body.digest() {
            Ok(payload) => payload,
            Err(error) => {
                return Reply::Refused(Refusal::new(RefusalKind::Unsupported, error.to_string()));
            }
        };
        let result = match action {
            ApprovalOperation::RequestApproval(request) => {
                self.handle_request(peer, op, payload, request)
            }
            ApprovalOperation::ApplyDecision { decision } => {
                self.handle_apply(peer, op, payload, decision)
            }
            ApprovalOperation::ReportOutcome { report } => {
                self.handle_report(peer, op, payload, report)
            }
            ApprovalOperation::WithdrawApproval {
                approval,
                seat,
                attempt,
                args_digest,
                reason,
            } => self.handle_withdraw(
                peer,
                op,
                payload,
                approval,
                seat,
                attempt,
                args_digest,
                &reason,
            ),
        };
        match result {
            Ok(reply) => reply,
            Err(error) => {
                crate::logging::warn(&format!("federation approval command refused: {error:#}"));
                let kind = if error.is::<rusqlite::Error>() || error.is::<std::io::Error>() {
                    RefusalKind::Unavailable
                } else {
                    RefusalKind::ApprovalNotPending
                };
                Reply::Refused(Refusal::new(kind, "approval operation not applied"))
            }
        }
    }

    fn ensure_store(&self) -> Result<()> {
        if !self.store.exists()? {
            self.store.initialize()?;
        }
        Ok(())
    }

    // ---- R side -----------------------------------------------------------

    fn handle_request(
        &self,
        peer: DaemonId,
        op: OpId,
        payload: Digest,
        request: RequestApproval,
    ) -> Result<Reply> {
        self.ensure_store()?;
        match request.canonical_digest() {
            Ok(digest) if digest == request.args_digest => {}
            Ok(_) => {
                return Ok(Reply::Refused(Refusal::new(
                    RefusalKind::ApprovalMismatch,
                    "card digest does not match its contents",
                )));
            }
            Err(error) => {
                return Ok(Reply::Refused(Refusal::new(
                    RefusalKind::Unsupported,
                    error.to_string(),
                )));
            }
        }
        let owner = budget::seat_executor(&self.home, request.seat)?;
        if owner != Some(peer) {
            return Ok(Reply::Refused(Refusal::new(
                RefusalKind::NotVisible,
                "the asking daemon does not execute that seat",
            )));
        }
        let result = self.store.commit(|db| {
            if let Some(existing) = store::receipt(db, peer, op)? {
                return Ok((
                    if existing.receipt.payload == payload {
                        Reply::ApprovalReceipt(existing)
                    } else {
                        super::budget::op_conflict()
                    },
                    false,
                ));
            }
            let exists: Option<i64> = db
                .query_row(
                    "SELECT 1 FROM pending WHERE approval=?1",
                    [request.approval.0.to_string()],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_some() {
                return Ok((
                    Reply::Refused(Refusal::new(
                        RefusalKind::OpConflict,
                        "approval ID already used for another card",
                    )),
                    false,
                ));
            }
            let deadline = request
                .timeout_ms
                .map(|ms| store::now_ms().saturating_add(i64::try_from(ms).unwrap_or(i64::MAX)));
            db.execute(
                "INSERT INTO pending(approval,peer,seat,attempt,class,digest,request,status,deadline_ms,created_ms)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,'pending',?8,?9)",
                params![
                    request.approval.0.to_string(),
                    peer.to_string(),
                    request.seat.0.to_string(),
                    request.attempt as i64,
                    serde_json::to_string(&request.class)?,
                    request.args_digest.to_string(),
                    serde_json::to_string(&request)?,
                    deadline,
                    store::now_ms(),
                ],
            )?;
            let receipt = ApprovalReceipt {
                receipt: Receipt {
                    op,
                    payload,
                    message: MessageId::derive(peer, op),
                },
                result: ApprovalResult::Pending,
            };
            store::save_receipt(db, peer, &receipt)?;
            Ok((Reply::ApprovalReceipt(receipt), true))
        })?;
        let (reply, created) = result;
        if created {
            self.show_card(request.approval, peer, request);
        }
        Ok(reply)
    }

    fn show_card(&self, approval: ApprovalId, peer: DaemonId, request: RequestApproval) {
        let sessions = match Links::load(&self.home.join("federation").join("links")) {
            Ok(links) => links.locals_for_daemon(peer),
            Err(error) => {
                crate::logging::warn(&format!("federation links unreadable: {error:#}"));
                Vec::new()
            }
        };
        if sessions.is_empty() {
            crate::logging::warn(&format!(
                "federation approval {approval} has no linked owner session on this daemon"
            ));
        }
        let questions =
            match card::local_questions(&request.payload, request.seat, &request.origin_host) {
                Ok(questions) => questions,
                Err(error) => {
                    crate::logging::warn(&format!(
                        "federation approval card {approval} invalid: {error:#}"
                    ));
                    return;
                }
            };
        let body = match request.payload.body.clone() {
            Some(value) => match serde_json::from_value::<jcode_applet_types::View>(value) {
                Ok(view) => Some(Box::new(view)),
                Err(error) => {
                    crate::logging::warn(&format!(
                        "federation approval body {approval} invalid: {error}"
                    ));
                    return;
                }
            },
            None => None,
        };
        let label = format!("seat {} on {}", request.seat.0, request.origin_host);
        let kind = card::kind_of(request.class);
        let this = self.this.get().cloned();
        tokio::spawn(async move {
            let opened =
                match crate::tool::interactive::open_remote(questions, kind, label, sessions, body)
                    .await
                {
                    Ok(opened) => opened,
                    Err(error) => {
                        crate::logging::warn(&format!(
                            "federation approval {approval} not shown: {error}"
                        ));
                        return;
                    }
                };
            if let Some(this) = this.as_ref().and_then(Weak::upgrade) {
                this.cards
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(approval, opened.request_id.clone());
            }
            card::timing("shown", approval, &[("host", request.origin_host.clone())]);
            let outcome = match opened.answer.await {
                Ok(Ok(answered)) => {
                    let response = serde_json::to_value(&answered.response).unwrap_or(Value::Null);
                    ApprovalDecision::Answered { response }
                }
                Ok(Err(crate::tool::interactive::AskFailure::WithdrawnWithReason(reason))) => {
                    ApprovalDecision::Withdrawn { reason }
                }
                Ok(Err(_)) | Err(_) => ApprovalDecision::Withdrawn {
                    reason: "the owner card closed".into(),
                },
            };
            if let Some(this) = this.as_ref().and_then(Weak::upgrade) {
                this.finish_card(approval, outcome);
            }
        });
    }

    /// Resolve one pending card exactly once and queue its decision for W.
    fn finish_card(&self, approval: ApprovalId, decision: ApprovalDecision) -> bool {
        let answered = matches!(decision, ApprovalDecision::Answered { .. });
        match finish_card_commit(&self.store, approval, decision) {
            Ok(changed) => {
                if changed {
                    if answered {
                        card::timing("answered", approval, &[]);
                    }
                    self.cards
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&approval);
                    self.reach
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&approval);
                }
                changed
            }
            Err(error) => {
                crate::logging::warn(&format!(
                    "federation approval {approval} card finish: {error:#}"
                ));
                false
            }
        }
    }

    #[cfg(test)]
    fn withdraw_local(&self, approval: ApprovalId, reason: &str) -> bool {
        let changed = self.finish_card(
            approval,
            ApprovalDecision::Withdrawn {
                reason: reason.to_owned(),
            },
        );
        if changed
            && let Some(request_id) = self
                .cards
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&approval)
                .cloned()
        {
            crate::tool::interactive::withdraw_remote(&request_id, reason);
        }
        changed
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_withdraw(
        &self,
        peer: DaemonId,
        op: OpId,
        payload: Digest,
        approval: ApprovalId,
        seat: SeatId,
        attempt: u64,
        args_digest: Digest,
        reason: &str,
    ) -> Result<Reply> {
        if !self.store.exists()? {
            return Ok(Reply::Refused(Refusal::new(
                RefusalKind::ApprovalNotPending,
                "no approval card on this daemon",
            )));
        }
        let reply = self.store.commit(|db| {
            if let Some(existing) = store::receipt(db, peer, op)? {
                return Ok(if existing.receipt.payload == payload {
                    Reply::ApprovalReceipt(existing)
                } else {
                    super::budget::op_conflict()
                });
            }
            let row: Option<(String, String, i64, String, String)> = db
                .query_row(
                    "SELECT peer,seat,attempt,digest,status FROM pending WHERE approval=?1",
                    [approval.0.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                )
                .optional()?;
            let Some((row_peer, row_seat, row_attempt, row_digest, status)) = row else {
                return Ok(Reply::Refused(Refusal::new(
                    RefusalKind::ApprovalNotPending,
                    "no approval card with that ID",
                )));
            };
            if row_peer != peer.to_string() {
                return Ok(Reply::Refused(Refusal::new(
                    RefusalKind::ApprovalForbidden,
                    "only the seat's executor may withdraw its card",
                )));
            }
            if row_seat != seat.0.to_string()
                || row_attempt != attempt as i64
                || row_digest != args_digest.to_string()
                || status != "pending"
            {
                return Ok(Reply::Refused(Refusal::new(
                    RefusalKind::ApprovalMismatch,
                    "withdrawal does not match a pending card",
                )));
            }
            let changed = db.execute(
                "UPDATE pending SET status='withdrawn', status_note=?2 WHERE approval=?1 AND status='pending'",
                params![approval.0.to_string(), format!("withdrawn by the seat: {reason}")],
            )?;
            if changed != 1 {
                return Ok(Reply::Refused(Refusal::new(
                    RefusalKind::ApprovalNotPending,
                    "the card was already resolved",
                )));
            }
            let owner_decision = OwnerDecision {
                approval,
                seat,
                attempt,
                args_digest,
                decision: ApprovalDecision::Withdrawn {
                    reason: reason.to_owned(),
                },
            };
            let decision_op = store::fresh_id();
            let command = Command {
                op: decision_op,
                body: Operation::Approval(ApprovalOperation::ApplyDecision {
                    decision: owner_decision,
                }),
                pull_timeout_ms: None,
            };
            store::enqueue(db, &format!("decision:{}", approval.0), peer, decision_op, &command)?;
            let receipt = ApprovalReceipt {
                receipt: Receipt {
                    op,
                    payload,
                    message: MessageId::derive(peer, op),
                },
                result: ApprovalResult::OutcomeRecorded,
            };
            store::save_receipt(db, peer, &receipt)?;
            Ok(Reply::ApprovalReceipt(receipt))
        })?;
        if matches!(reply, Reply::ApprovalReceipt(_)) {
            let card_id = self
                .cards
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&approval);
            if let Some(request_id) = card_id {
                crate::tool::interactive::withdraw_remote(&request_id, reason);
            }
        }
        Ok(reply)
    }

    fn handle_report(
        &self,
        peer: DaemonId,
        op: OpId,
        payload: Digest,
        report: ApprovalReport,
    ) -> Result<Reply> {
        if !self.store.exists()? {
            return Ok(Reply::Refused(Refusal::new(
                RefusalKind::ApprovalNotPending,
                "no approval card on this daemon",
            )));
        }
        let reply = self.store.commit(|db| {
            if let Some(existing) = store::receipt(db, peer, op)? {
                return Ok(if existing.receipt.payload == payload {
                    Reply::ApprovalReceipt(existing)
                } else {
                    super::budget::op_conflict()
                });
            }
            let row: Option<(String, String, i64, String)> = db
                .query_row(
                    "SELECT peer,seat,attempt,digest FROM pending WHERE approval=?1",
                    [report.approval.0.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let Some((row_peer, seat, attempt, digest)) = row else {
                return Ok(Reply::Refused(Refusal::new(
                    RefusalKind::ApprovalNotPending,
                    "no approval card with that ID",
                )));
            };
            if row_peer != peer.to_string() {
                return Ok(Reply::Refused(Refusal::new(
                    RefusalKind::ApprovalForbidden,
                    "only the seat's executor may report an outcome",
                )));
            }
            let matches = seat == report.seat.0.to_string()
                && attempt == report.attempt as i64
                && digest == report.args_digest.to_string();
            if !matches {
                return Ok(Reply::Refused(Refusal::new(
                    RefusalKind::ApprovalMismatch,
                    "report does not match the card",
                )));
            }
            let note = match &report.outcome {
                ReportedOutcome::Applied => "seat applied the decision".to_owned(),
                ReportedOutcome::Refused { detail } => format!("seat refused: {detail}"),
            };
            db.execute(
                "UPDATE pending SET status_note=?2 WHERE approval=?1",
                params![report.approval.0.to_string(), note],
            )?;
            let receipt = ApprovalReceipt {
                receipt: Receipt {
                    op,
                    payload,
                    message: MessageId::derive(peer, op),
                },
                result: ApprovalResult::OutcomeRecorded,
            };
            store::save_receipt(db, peer, &receipt)?;
            Ok(Reply::ApprovalReceipt(receipt))
        })?;
        if matches!(reply, Reply::ApprovalReceipt(_)) {
            match &report.outcome {
                ReportedOutcome::Applied => card::timing(
                    "reported",
                    report.approval,
                    &[("outcome", "applied".into())],
                ),
                ReportedOutcome::Refused { detail } => card::timing(
                    "reported",
                    report.approval,
                    &[("outcome", "refused".into()), ("detail", detail.clone())],
                ),
            }
        }
        Ok(reply)
    }

    // ---- W side -----------------------------------------------------------

    fn raise(
        self: &Arc<Self>,
        route: RemoteRoute,
        kind: crate::protocol::AskKind,
        questions: Vec<crate::protocol::AskQuestion>,
        body: Option<Box<jcode_applet_types::View>>,
        timeout_ms: Option<u64>,
    ) -> Result<Raised, ApprovalRefusal> {
        let class = card::class_of(kind).ok_or_else(|| {
            ApprovalRefusal::Invalid("approval class is not routed remotely".into())
        })?;
        let approval = ApprovalId(store::fresh_id());
        let (tx, rx) = oneshot::channel();
        self.waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(approval, tx);
        let body_json = body
            .as_ref()
            .map(|view| serde_json::to_value(view.as_ref()))
            .transpose()
            .map_err(|error| ApprovalRefusal::Invalid(error.to_string()))?;
        let result = raise_persisted(
            &self.home, route, approval, class, &questions, body_json, timeout_ms, None,
        );
        match result {
            Ok((_, digest)) => {
                card::timing(
                    "asked",
                    approval,
                    &[
                        ("seat", route.seat.0.to_string()),
                        ("digest", digest.to_string()),
                    ],
                );
                Ok(Raised {
                    approval,
                    digest,
                    answer: rx,
                })
            }
            Err(error) => {
                self.waiters
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&approval);
                Err(ApprovalRefusal::Invalid(format!("{error:#}")))
            }
        }
    }

    /// Reattach a waiter to a parked request after W restarts. If a decision
    /// was already redeemed, its stored outcome is returned immediately.
    pub(super) fn attach_waiter(
        &self,
        approval: ApprovalId,
    ) -> Result<oneshot::Receiver<Result<OwnerDecision, ApprovalRefusal>>, ApprovalRefusal> {
        let refused = |detail: &str| ApprovalRefusal::Refused(detail.to_owned());
        if !self.store.exists().unwrap_or(false) {
            return Err(refused("no approval is parked on this daemon"));
        }
        let db = self
            .store
            .connect()
            .map_err(|error| ApprovalRefusal::Refused(format!("approval store: {error:#}")))?;
        let (tx, rx) = oneshot::channel();
        let mut waiters = self
            .waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let row: Option<(String, Option<String>, i64)> = db
            .query_row(
                "SELECT state,decision,redeemed FROM requests WHERE approval=?1",
                [approval.0.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|error| ApprovalRefusal::Refused(format!("approval store: {error:#}")))?;
        let Some((state, decision, redeemed)) = row else {
            return Err(ApprovalRefusal::Refused(
                "no parked approval with that ID".to_owned(),
            ));
        };
        if state == "decided" && redeemed != 0 {
            let Some(json) = decision else {
                return Err(ApprovalRefusal::Refused(
                    "decided approval has no stored decision".to_owned(),
                ));
            };
            let decision: OwnerDecision = serde_json::from_str(&json)
                .map_err(|error| ApprovalRefusal::Invalid(error.to_string()))?;
            let mapped = match decision.decision {
                ApprovalDecision::Answered { .. } => Ok(decision),
                ApprovalDecision::Withdrawn { reason } => Err(ApprovalRefusal::Withdrawn(reason)),
                ApprovalDecision::TimedOut => Err(ApprovalRefusal::TimedOut),
            };
            if tx.send(mapped).is_err() {
                crate::logging::debug("federation approval restored waiter left");
            }
            return Ok(rx);
        }
        if state != "parked" {
            return Err(ApprovalRefusal::Refused(
                "approval is no longer pending".to_owned(),
            ));
        }
        waiters.insert(approval, tx);
        Ok(rx)
    }

    fn handle_apply(
        &self,
        peer: DaemonId,
        op: OpId,
        payload: Digest,
        decision: OwnerDecision,
    ) -> Result<Reply> {
        if !self.store.exists()? {
            return Ok(Reply::Refused(Refusal::new(
                RefusalKind::ApprovalNotPending,
                "no approval is parked on this daemon",
            )));
        }
        let (reply, delivery) = self.store.commit(|db| {
            if let Some(existing) = store::receipt(db, peer, op)? {
                return Ok((
                    if existing.receipt.payload == payload {
                        Reply::ApprovalReceipt(existing)
                    } else {
                        super::budget::op_conflict()
                    },
                    None,
                ));
            }
            let pending: Option<i64> = db
                .query_row(
                    "SELECT 1 FROM pending WHERE approval=?1",
                    [decision.approval.0.to_string()],
                    |row| row.get(0),
                )
                .optional()?;
            if pending.is_some() {
                return Ok((
                    Reply::Refused(Refusal::new(
                        RefusalKind::ApprovalForbidden,
                        "a federation peer cannot answer an owner approval",
                    )),
                    None,
                ));
            }
            let row: Option<(String, i64, String, String, String, i64, Option<String>)> = db
                .query_row(
                    "SELECT seat,attempt,peer,digest,state,redeemed,effect FROM requests WHERE approval=?1",
                    [decision.approval.0.to_string()],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                        ))
                    },
                )
                .optional()?;
            let Some((seat, attempt, row_peer, digest, state, redeemed, effect)) = row else {
                return Ok((
                    Reply::Refused(Refusal::new(
                        RefusalKind::ApprovalNotPending,
                        "no parked approval with that ID",
                    )),
                    None,
                ));
            };
            if row_peer != peer.to_string() {
                return Ok((
                    Reply::Refused(Refusal::new(
                        RefusalKind::ApprovalForbidden,
                        "only the seat's coordinator daemon may hand this seat a decision",
                    )),
                    None,
                ));
            }
            if state != "parked" || redeemed != 0 {
                return Ok((
                    Reply::Refused(Refusal::new(
                        RefusalKind::ApprovalAlreadyRedeemed,
                        "this single-use decision was already redeemed",
                    )),
                    None,
                ));
            }
            let seat = SeatId(seat.parse()?);
            let digest: Digest = digest.parse()?;
            if decision.seat != seat || decision.attempt != attempt as u64 || decision.args_digest != digest
            {
                return Ok((
                    Reply::Refused(Refusal::new(
                        RefusalKind::ApprovalMismatch,
                        "the decision does not match the journaled card",
                    )),
                    None,
                ));
            }
            let changed = db.execute(
                "UPDATE requests SET state='decided', redeemed=1, decision=?2, decision_op=?3
                 WHERE approval=?1 AND redeemed=0",
                params![
                    decision.approval.0.to_string(),
                    serde_json::to_string(&decision)?,
                    op.to_string(),
                ],
            )?;
            if changed != 1 {
                return Ok((
                    Reply::Refused(Refusal::new(
                        RefusalKind::ApprovalAlreadyRedeemed,
                        "this single-use decision was already redeemed",
                    )),
                    None,
                ));
            }
            let receipt = ApprovalReceipt {
                receipt: Receipt {
                    op,
                    payload,
                    message: MessageId::derive(peer, op),
                },
                result: ApprovalResult::Applied,
            };
            store::save_receipt(db, peer, &receipt)?;
            Ok((
                Reply::ApprovalReceipt(receipt),
                Some((decision.clone(), effect)),
            ))
        })?;
        if let Some((decision, effect)) = delivery {
            self.deliver(decision, effect);
        }
        Ok(reply)
    }

    fn deliver(&self, decision: OwnerDecision, effect: Option<String>) {
        let approval = decision.approval;
        let mapped = match &decision.decision {
            ApprovalDecision::Answered { response } => {
                serde_json::from_value::<crate::protocol::AskResponse>(response.clone())
                    .map(|_| decision.clone())
                    .map_err(|error| ApprovalRefusal::Invalid(error.to_string()))
            }
            ApprovalDecision::Withdrawn { reason } => {
                Err(ApprovalRefusal::Withdrawn(reason.clone()))
            }
            ApprovalDecision::TimedOut => Err(ApprovalRefusal::TimedOut),
        };
        let waiter = self
            .waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&approval);
        if let Some(waiter) = waiter
            && waiter.send(mapped.clone()).is_err()
        {
            crate::logging::debug("federation approval waiter left before the decision arrived");
        }
        let applied = matches!(decision.decision, ApprovalDecision::Answered { .. });
        if let Some(effect) = effect.filter(|_| applied) {
            let outcome = match fixture::run_effect(&effect) {
                Ok(()) => {
                    self.mark_effect_done(approval);
                    ReportedOutcome::Applied
                }
                Err(error) => ReportedOutcome::Refused {
                    detail: format!("{error:#}"),
                },
            };
            card::timing(
                "effect",
                approval,
                &[(
                    "outcome",
                    match &outcome {
                        ReportedOutcome::Applied => "applied".into(),
                        ReportedOutcome::Refused { detail } => format!("refused: {detail}"),
                    },
                )],
            );
            self.report(decision, outcome);
        }
    }

    fn mark_effect_done(&self, approval: ApprovalId) {
        let result = self.store.commit(|db| {
            db.execute(
                "UPDATE requests SET effect_done=1 WHERE approval=?1",
                [approval.0.to_string()],
            )?;
            Ok(())
        });
        if let Err(error) = result {
            crate::logging::warn(&format!("federation approval effect mark: {error:#}"));
        }
    }

    fn report(&self, decision: OwnerDecision, outcome: ReportedOutcome) {
        let report = ApprovalReport {
            approval: decision.approval,
            seat: decision.seat,
            attempt: decision.attempt,
            args_digest: decision.args_digest,
            outcome,
        };
        let queued = self.store.commit(|db| {
            let peer: Option<(String,)> = db
                .query_row(
                    "SELECT peer FROM requests WHERE approval=?1",
                    [decision.approval.0.to_string()],
                    |row| Ok((row.get(0)?,)),
                )
                .optional()?;
            let Some((peer,)) = peer else { return Ok(()) };
            let peer: DaemonId = peer.parse()?;
            let op = store::fresh_id();
            let command = Command {
                op,
                body: Operation::Approval(ApprovalOperation::ReportOutcome {
                    report: report.clone(),
                }),
                pull_timeout_ms: None,
            };
            store::enqueue(
                db,
                &format!("report:{}", decision.approval.0),
                peer,
                op,
                &command,
            )
        });
        if let Err(error) = queued {
            crate::logging::warn(&format!("federation approval report queue: {error:#}"));
        }
    }

    fn on_rejected(&self, job: &str, reason: &str) {
        let Some((kind, approval)) = job.split_once(':') else {
            return;
        };
        let Ok(op) = approval.parse::<OpId>() else {
            return;
        };
        let approval = ApprovalId(op);
        match kind {
            "request" => {
                if let Some(waiter) = self
                    .waiters
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&approval)
                {
                    if waiter
                        .send(Err(ApprovalRefusal::Refused(reason.to_owned())))
                        .is_err()
                    {
                        crate::logging::debug("federation approval waiter left before refusal");
                    }
                }
                let result = self.store.commit(|db| {
                    db.execute(
                        "UPDATE requests SET state='cancelled' WHERE approval=?1 AND state='parked'",
                        [approval.0.to_string()],
                    )?;
                    Ok(())
                });
                if let Err(error) = result {
                    crate::logging::warn(&format!("federation approval cancel: {error:#}"));
                }
            }
            "decision" => {
                let result = self.store.commit(|db| {
                    db.execute(
                        "UPDATE pending SET status_note=?2 WHERE approval=?1",
                        params![
                            approval.0.to_string(),
                            format!("decision refused: {reason}")
                        ],
                    )?;
                    Ok(())
                });
                if let Err(error) = result {
                    crate::logging::warn(&format!("federation approval note: {error:#}"));
                }
            }
            _ => {}
        }
    }

    // ---- background -------------------------------------------------------

    async fn deliver_batch(&self) -> Result<()> {
        outbox::deliver_batch(self).await
    }
}

fn finish_card_commit(
    store: &Store,
    approval: ApprovalId,
    decision: ApprovalDecision,
) -> Result<bool> {
    let kind = match &decision {
        ApprovalDecision::Answered { .. } => "answered",
        ApprovalDecision::Withdrawn { .. } => "withdrawn",
        ApprovalDecision::TimedOut => "timed_out",
    };
    store.commit(|db| {
        let row: Option<(String, String, i64, String)> = db
            .query_row(
                "SELECT peer,seat,attempt,digest FROM pending WHERE approval=?1 AND status='pending'",
                [approval.0.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((peer, seat, attempt, digest)) = row else {
            return Ok(false);
        };
        let peer: DaemonId = peer.parse()?;
        let seat = SeatId(seat.parse()?);
        let digest: Digest = digest.parse()?;
        let owner_decision = OwnerDecision {
            approval,
            seat,
            attempt: attempt as u64,
            args_digest: digest,
            decision,
        };
        let changed = db.execute(
            "UPDATE pending SET status=?2 WHERE approval=?1 AND status='pending'",
            params![approval.0.to_string(), kind],
        )?;
        if changed != 1 {
            return Ok(false);
        }
        let op = store::fresh_id();
        let command = Command {
            op,
            body: Operation::Approval(ApprovalOperation::ApplyDecision {
                decision: owner_decision,
            }),
            pull_timeout_ms: None,
        };
        store::enqueue(db, &format!("decision:{}", approval.0), peer, op, &command)?;
        Ok(true)
    })
}

fn raise_persisted(
    home: &Path,
    route: RemoteRoute,
    approval: ApprovalId,
    class: jcode_federation_types::approval::ApprovalClass,
    questions: &[crate::protocol::AskQuestion],
    body: Option<Value>,
    timeout_ms: Option<u64>,
    effect: Option<Value>,
) -> Result<(ApprovalId, Digest)> {
    let store = Store::new(home);
    if !store.exists()? {
        store.initialize()?;
    }
    let payload = card::payload_of(questions, body.as_ref())?;
    let draft = RequestApproval {
        approval,
        seat: route.seat,
        attempt: route.attempt,
        class,
        origin_host: card::host_label(),
        payload,
        args_digest: "0".repeat(64).parse()?,
        timeout_ms,
    };
    let (request, digest) = draft.seal()?;
    let op = store::fresh_id();
    let command = Command {
        op,
        body: Operation::Approval(ApprovalOperation::RequestApproval(request.clone())),
        pull_timeout_ms: None,
    };
    store.commit(|db| {
        db.execute(
            "INSERT INTO requests(approval,seat,attempt,peer,class,digest,op,request,state,effect,created_ms)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,'parked',?9,?10)",
            params![
                approval.0.to_string(),
                route.seat.0.to_string(),
                route.attempt as i64,
                route.peer.to_string(),
                serde_json::to_string(&request.class)?,
                digest.to_string(),
                op.to_string(),
                serde_json::to_string(&request)?,
                effect.as_ref().map(serde_json::to_string).transpose()?,
                store::now_ms(),
            ],
        )?;
        store::enqueue(
            db,
            &format!("request:{}", approval.0),
            route.peer,
            op,
            &command,
        )
    })?;
    Ok((approval, digest))
}

/// The coordinator and seat a local session's approvals route to, if the
/// session is bound to a remote coordinator.
pub(crate) fn route_for_ask(session: &str, kind: crate::protocol::AskKind) -> Option<RemoteRoute> {
    card::class_of(kind)?;
    route_for_session(session)
}

pub(crate) fn route_for_session(session: &str) -> Option<RemoteRoute> {
    let home = match crate::storage::jcode_dir() {
        Ok(home) => home,
        Err(error) => {
            crate::logging::debug(&format!("approval route home unavailable: {error:#}"));
            return None;
        }
    };
    let binding = match budget::session_binding(&home, session) {
        Ok(binding) => binding,
        Err(error) => {
            crate::logging::warn(&format!("approval route binding unreadable: {error:#}"));
            return None;
        }
    };
    let (seat, peer) = binding?;
    Some(RemoteRoute {
        peer,
        seat,
        attempt: DEFAULT_ATTEMPT,
    })
}

fn instance_current() -> Option<Arc<Approvals>> {
    let home = match crate::storage::jcode_dir() {
        Ok(home) => home,
        Err(error) => {
            crate::logging::debug(&format!("approval instance home unavailable: {error:#}"));
            return None;
        }
    };
    INSTANCES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&home)
        .cloned()
}
