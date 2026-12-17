//! R-side background work for pending cards: timeout, withdrawals and seat
//! reachability shown on the card.

use super::*;

impl Approvals {
    pub(super) async fn reap(&self) {
        if !self.store.exists().unwrap_or(false) {
            return;
        }
        self.reap_timeouts_and_status().await;
        if self.reach_probe.load(Ordering::SeqCst) {
            self.probe_reachability().await;
        }
    }

    async fn reap_timeouts_and_status(&self) {
        let cards: Vec<(ApprovalId, String)> = self
            .cards
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(approval, request_id)| (*approval, request_id.clone()))
            .collect();
        let store = self.store.clone();
        let now = store::now_ms();
        let rows = tokio::task::spawn_blocking(
            move || -> Result<Vec<(String, Option<i64>, Option<String>)>> {
                let db = store.connect()?;
                let mut query = db.prepare(
                    "SELECT approval,deadline_ms,status FROM pending WHERE status='pending'",
                )?;
                let rows = query
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            },
        )
        .await;
        let Ok(Ok(rows)) = rows else {
            return;
        };
        let mut live = Vec::new();
        for (approval, deadline, status) in rows {
            let Ok(op) = approval.parse::<OpId>() else {
                continue;
            };
            let approval = ApprovalId(op);
            if status.as_deref() == Some("pending") {
                if deadline.is_some_and(|deadline| deadline <= now) {
                    if self.finish_card(approval, ApprovalDecision::TimedOut)
                        && let Some((_, request_id)) = cards.iter().find(|(id, _)| *id == approval)
                    {
                        crate::tool::interactive::withdraw_remote(
                            request_id,
                            "The approval card timed out on this coordinator.",
                        );
                    }
                } else {
                    live.push(approval);
                }
            }
        }
        for (approval, request_id) in &cards {
            if live.contains(approval) {
                continue;
            }
            let status = query_status(&self.store, *approval);
            if status.as_deref() == Some("pending") {
                continue;
            }
            self.cards
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(approval);
            let reason = match status.as_deref() {
                Some("withdrawn") => {
                    "The approval card was withdrawn on this coordinator.".to_owned()
                }
                Some("timed_out") => "The approval card timed out on this coordinator.".to_owned(),
                _ => "The approval card closed on this coordinator.".to_owned(),
            };
            crate::tool::interactive::withdraw_remote(request_id, &reason);
        }
    }

    async fn probe_reachability(&self) {
        let store = self.store.clone();
        let pending =
            tokio::task::spawn_blocking(move || -> Result<Vec<(String, String, String)>> {
                let db = store.connect()?;
                let mut query =
                    db.prepare("SELECT approval,peer,request FROM pending WHERE status='pending'")?;
                let rows = query.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row?);
                }
                Ok(out)
            })
            .await;
        let Ok(Ok(rows)) = pending else {
            return;
        };
        for (approval, peer, request) in rows {
            let (Ok(op), Ok(peer)) = (approval.parse::<OpId>(), peer.parse::<DaemonId>()) else {
                continue;
            };
            let approval = ApprovalId(op);
            let reachable = self
                .outbox
                .request(
                    peer,
                    Request::Hello(Hello::new(0)),
                    tokio::time::Instant::now() + Duration::from_millis(1500),
                )
                .await
                .is_ok_and(|reply| matches!(reply, Reply::Hello(_)));
            let previous = self
                .reach
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(approval, reachable);
            if previous == Some(reachable) {
                continue;
            }
            let reported = serde_json::from_str::<RequestApproval>(&request)
                .map(|request| request.origin_host)
                .unwrap_or_else(|_| "unknown".into());
            let own_name = card::peer_label(&self.home, peer);
            let host = card::host_text(peer, own_name.as_deref(), &reported);
            let status = (!reachable)
                .then(|| format!("Seat unreachable: waiting for the seat on {host} to reconnect"));
            if let Some(request_id) = self
                .cards
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&approval)
                .cloned()
            {
                crate::tool::interactive::set_remote_status(&request_id, status);
            }
            card::timing(
                "reachability",
                approval,
                &[("reachable", reachable.to_string())],
            );
        }
    }
}

fn query_status(store: &Store, approval: ApprovalId) -> Option<String> {
    let db = match store.connect() {
        Ok(db) => db,
        Err(error) => {
            crate::logging::warn(&format!("federation approval status read: {error:#}"));
            return None;
        }
    };
    match db
        .query_row(
            "SELECT status FROM pending WHERE approval=?1",
            [approval.0.to_string()],
            |row| row.get(0),
        )
        .optional()
    {
        Ok(status) => status,
        Err(error) => {
            crate::logging::warn(&format!("federation approval status row: {error:#}"));
            None
        }
    }
}

pub(super) async fn reaper_forever(approvals: Weak<Approvals>) {
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let Some(approvals) = approvals.upgrade() else {
            return;
        };
        approvals.reap().await;
    }
}

pub(super) fn finish_card_mark(
    approvals: &Approvals,
    approval: ApprovalId,
    answered: bool,
    changed: bool,
) {
    if !changed {
        return;
    }
    if answered {
        card::timing("answered", approval, &[]);
    }
    approvals
        .cards
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&approval);
    approvals
        .reach
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&approval);
}

/// Retain an owner's decision across transient storage failures instead
/// of dropping it after the card has already closed.
pub(super) async fn finish_card_with_retry(
    approvals: &Approvals,
    approval: ApprovalId,
    decision: ApprovalDecision,
) -> bool {
    let answered = matches!(decision, ApprovalDecision::Answered { .. });
    let mut delay = Duration::from_millis(200);
    loop {
        match finish_card_commit(&approvals.store, approval, decision.clone()) {
            Ok(changed) => {
                finish_card_mark(approvals, approval, answered, changed);
                return changed;
            }
            Err(error) => {
                crate::logging::warn(&format!(
                    "federation approval {approval} decision is retained and retried: {error:#}"
                ));
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(5));
            }
        }
    }
}
