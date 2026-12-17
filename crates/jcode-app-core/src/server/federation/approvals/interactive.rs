//! Interactive `ask` integration on W: blocking asks and deferred open/wait
//! cards raised against the coordinator.

use super::*;

/// Raise a remote approval and return its ID with a receiver that maps the
/// owner's decision to an `AskResponse` (or a typed refusal). The caller
/// registers a hidden local pending entry and completes it through the normal
/// interactive finish path, which saves MCP grants and wakes deferred asks.
pub(crate) fn raise_remote_approval(
    route: RemoteRoute,
    kind: crate::protocol::AskKind,
    questions: Vec<crate::protocol::AskQuestion>,
    body: Option<Box<jcode_applet_types::View>>,
) -> std::result::Result<
    (
        ApprovalId,
        oneshot::Receiver<
            std::result::Result<crate::protocol::AskResponse, crate::tool::interactive::AskFailure>,
        >,
    ),
    crate::tool::interactive::AskFailure,
> {
    use crate::tool::interactive::AskFailure;
    let Some(approvals) = instance_current() else {
        return Err(AskFailure::WithdrawnWithReason(
            "federation approvals are not running on this daemon".into(),
        ));
    };
    let raised = approvals
        .raise(route, kind, questions, body, None)
        .map_err(|refusal| AskFailure::WithdrawnWithReason(refusal.to_string()))?;
    let approval = raised.approval;
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let result = map_decision_answer(approval, raised.answer).await;
        if tx.send(result).is_err() {
            crate::logging::debug("federation approval waiter left before the answer");
        }
    });
    Ok((approval, rx))
}

fn parse_remote_approval(request_id: &str) -> Option<ApprovalId> {
    let rest = request_id
        .strip_prefix("remote-blocking-")
        .or_else(|| request_id.strip_prefix("remote-deferred-"))?;
    match rest.parse::<OpId>() {
        Ok(op) => Some(ApprovalId(op)),
        Err(_) => None,
    }
}

/// Reconnect a restored remote pending entry to its approval waiter, so an
/// answer on R still resolves the restored card after a safe reload.
pub(crate) fn restored_remote_approval(
    request_id: &str,
) -> Option<
    oneshot::Receiver<
        std::result::Result<crate::protocol::AskResponse, crate::tool::interactive::AskFailure>,
    >,
> {
    use crate::tool::interactive::AskFailure;
    let approval = parse_remote_approval(request_id)?;
    let approvals = instance_current()?;
    let raw = match attach_waiter(&approvals, approval) {
        Ok(raw) => raw,
        Err(refusal) => {
            let (tx, rx) = oneshot::channel();
            if tx
                .send(Err(AskFailure::WithdrawnWithReason(refusal.to_string())))
                .is_err()
            {
                crate::logging::debug("federation approval restored refusal dropped");
            }
            return Some(rx);
        }
    };
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let result = map_decision_answer(approval, raw).await;
        if tx.send(result).is_err() {
            crate::logging::debug("federation approval restored waiter left before the answer");
        }
    });
    Some(rx)
}

async fn map_decision_answer(
    approval: ApprovalId,
    answer: oneshot::Receiver<Result<OwnerDecision, ApprovalRefusal>>,
) -> std::result::Result<crate::protocol::AskResponse, crate::tool::interactive::AskFailure> {
    use crate::tool::interactive::AskFailure;
    match answer.await {
        Ok(Ok(decision)) => match decision.decision {
            ApprovalDecision::Answered { response } => {
                match serde_json::from_value::<crate::protocol::AskResponse>(response) {
                    Ok(response) => {
                        card::timing("resumed", approval, &[]);
                        Ok(response)
                    }
                    Err(error) => Err(AskFailure::Invalid(error.to_string())),
                }
            }
            ApprovalDecision::Withdrawn { reason } => Err(AskFailure::WithdrawnWithReason(
                ApprovalRefusal::Withdrawn(reason).to_string(),
            )),
            ApprovalDecision::TimedOut => {
                card::timing("resumed_refused", approval, &[("reason", "timeout".into())]);
                Err(AskFailure::WithdrawnWithReason(
                    ApprovalRefusal::TimedOut.to_string(),
                ))
            }
        },
        Ok(Err(refusal)) => {
            card::timing(
                "resumed_refused",
                approval,
                &[("reason", refusal.to_string())],
            );
            Err(AskFailure::WithdrawnWithReason(refusal.to_string()))
        }
        Err(_) => Err(AskFailure::Withdrawn),
    }
}

/// Withdraw a remote approval from W (open deferred asks that were withdrawn,
/// or a blocking ask whose waiting future was cancelled).
pub(crate) fn withdraw_remote_approval(approval: ApprovalId, reason: &str) -> Result<()> {
    let Some(approvals) = instance_current() else {
        anyhow::bail!("federation approvals are not running on this daemon");
    };
    approvals.store.commit(|db| {
        let row: Option<(String, String, i64, String)> = db
            .query_row(
                "SELECT peer,seat,attempt,digest FROM requests WHERE approval=?1 AND state='parked'",
                [approval.0.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((peer, seat, attempt, digest)) = row else {
            return Ok(());
        };
        let peer: DaemonId = peer.parse()?;
        let op = store::fresh_id();
        let command = Command {
            op,
            body: Operation::Approval(ApprovalOperation::WithdrawApproval {
                approval,
                seat: SeatId(seat.parse()?),
                attempt: attempt as u64,
                args_digest: digest.parse()?,
                reason: reason.to_owned(),
            }),
            pull_timeout_ms: None,
        };
        store::enqueue(db, &format!("withdraw:{}", approval.0), peer, op, &command)
    })
}

/// Reattach a waiter to a parked request after W restarts. If a decision
/// was already redeemed, its stored outcome is returned immediately.
pub(super) fn attach_waiter(
    approvals: &Approvals,
    approval: ApprovalId,
) -> Result<oneshot::Receiver<Result<OwnerDecision, ApprovalRefusal>>, ApprovalRefusal> {
    let refused = |detail: &str| ApprovalRefusal::Refused(detail.to_owned());
    if !approvals.store.exists().unwrap_or(false) {
        return Err(refused("no approval is parked on this daemon"));
    }
    let db = approvals
        .store
        .connect()
        .map_err(|error| ApprovalRefusal::Refused(format!("approval store: {error:#}")))?;
    let (tx, rx) = oneshot::channel();
    let mut waiters = approvals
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
