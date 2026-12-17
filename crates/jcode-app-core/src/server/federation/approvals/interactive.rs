//! Interactive `ask` integration on W: blocking asks and deferred open/wait
//! cards raised against the coordinator.

use super::*;

/// Open a deferred remote ask (`ask action=open`) through the same journal
/// and operation path as a blocking ask. `wait` consumes the returned receiver.
pub(crate) fn open_remote_deferred(
    route: RemoteRoute,
    request: crate::tool::interactive::AskRequest,
    body: Option<Box<jcode_applet_types::View>>,
) -> std::result::Result<
    (
        String,
        oneshot::Receiver<
            std::result::Result<
                crate::tool::interactive::AnsweredAsk,
                crate::tool::interactive::AskFailure,
            >,
        >,
    ),
    crate::tool::interactive::AskFailure,
> {
    use crate::tool::interactive::AskFailure;
    let questions = request.questions.clone();
    let kind = request.kind;
    let Some(approvals) = instance_current() else {
        return Err(AskFailure::WithdrawnWithReason(
            "federation approvals are not running on this daemon".into(),
        ));
    };
    let raised = approvals
        .raise(route, kind, questions.clone(), body, None)
        .map_err(|refusal| AskFailure::WithdrawnWithReason(refusal.to_string()))?;
    let approval = raised.approval;
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let result = map_remote_answer(approval, questions, raised.answer).await;
        if tx.send(result).is_err() {
            crate::logging::debug("federation approval deferred waiter left before the answer");
        }
    });
    Ok((format!("remote-deferred-{}", approval.0), rx))
}

/// Withdraw a remote approval from W (open deferred asks that were withdrawn,
/// or a blocking ask whose waiting future was cancelled).
pub(crate) fn withdraw_remote_approval(approval: ApprovalId, reason: &str) -> Result<()> {
    let Some(approvals) = instance_current() else {
        anyhow::bail!("federation approvals are not running on this daemon");
    };
    withdraw_for_approvals(&approvals, approval, reason)
}

fn withdraw_for_approvals(approvals: &Approvals, approval: ApprovalId, reason: &str) -> Result<()> {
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

async fn map_remote_answer(
    approval: ApprovalId,
    questions: Vec<crate::protocol::AskQuestion>,
    answer: oneshot::Receiver<Result<OwnerDecision, ApprovalRefusal>>,
) -> std::result::Result<crate::tool::interactive::AnsweredAsk, crate::tool::interactive::AskFailure>
{
    use crate::tool::interactive::{AnsweredAsk, AskFailure};
    match answer.await {
        Ok(Ok(decision)) => match decision.decision {
            ApprovalDecision::Answered { response } => {
                match serde_json::from_value::<crate::protocol::AskResponse>(response) {
                    Ok(response) => {
                        card::timing("resumed", approval, &[]);
                        Ok(AnsweredAsk {
                            questions,
                            response,
                            by: "the owner UI on the coordinator".into(),
                        })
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

struct ParkedGuard {
    approvals: Arc<Approvals>,
    approval: ApprovalId,
    armed: bool,
}

impl Drop for ParkedGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.approvals
            .waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.approval);
        if let Err(error) = withdraw_for_approvals(
            &self.approvals,
            self.approval,
            "the asking call was cancelled",
        ) {
            crate::logging::warn(&format!(
                "federation approval cancellation withdrawal failed: {error:#}"
            ));
        }
    }
}

/// Raise a remote approval through the daemon for a bound session. F4d calls
/// the typed `Approvals::raise` path with real attempts; this wrapper is the
/// interactive `ask` entrance. The future parks until R's decision arrives.
pub(crate) async fn ask_remote(
    route: RemoteRoute,
    request: crate::tool::interactive::AskRequest,
    body: Option<Box<jcode_applet_types::View>>,
) -> std::result::Result<crate::tool::interactive::AnsweredAsk, crate::tool::interactive::AskFailure>
{
    use crate::tool::interactive::{AskFailure, AskRequest};
    let AskRequest {
        questions, kind, ..
    } = request;
    let Some(approvals) = instance_current() else {
        return Err(AskFailure::WithdrawnWithReason(
            "federation approvals are not running on this daemon".into(),
        ));
    };
    let raised = match approvals.raise(route, kind, questions.clone(), body, None) {
        Ok(raised) => raised,
        Err(refusal) => return Err(AskFailure::WithdrawnWithReason(refusal.to_string())),
    };
    let approval = raised.approval;
    let mut guard = ParkedGuard {
        approvals: Arc::clone(&approvals),
        approval,
        armed: true,
    };
    let result = map_remote_answer(approval, questions, raised.answer).await;
    guard.armed = false;
    result
}
