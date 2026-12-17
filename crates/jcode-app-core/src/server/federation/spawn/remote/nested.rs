//! Nested child proxying, relayed stops, and remote report wake delivery.

use super::*;

impl Coordinator {
    pub(crate) async fn handle_report(
        &self,
        peer: DaemonId,
        op: OpId,
        payload: jcode_federation_types::Digest,
        report: &WorkerReport,
    ) -> SpawnReply {
        if let Some(reply) = super::super::report::existing_reply(&self.store, peer, op, payload) {
            return reply;
        }
        let previous = match super::super::report::load_seat(&self.store, peer, report) {
            Ok(seat) => seat,
            Err(reply) => return *reply,
        };
        if let Err(reply) = super::super::report::store_update(&self.store, peer, report) {
            return *reply;
        }
        // A nested child's owner lives on the daemon that hosts its parent
        // worker. Relay there before acknowledging the executor; replaying
        // the same report operation is deduplicated by the receiver.
        if let Some(parent_id) = previous.parent {
            let Some(SeatBody::Coordinator(parent)) = self.store.current_seat_logged(parent_id)
            else {
                return SpawnReply::Refused(SpawnRefusal::new(
                    SpawnRefusalKind::NotVisible,
                    "the parent seat is not here",
                ));
            };
            let command = SpawnCommand {
                op,
                body: SpawnOperation::Report(report.clone()),
            };
            let relayed = self
                .transport
                .request(parent.peer, Request::Spawn(command))
                .await;
            let delivered = matches!(
                relayed,
                Ok(Reply::Spawn(SpawnReply::Receipt(ref receipt)))
                    if receipt.op == op && receipt.payload == payload
            );
            if !delivered {
                return SpawnReply::Refused(SpawnRefusal::new(
                    SpawnRefusalKind::Unavailable,
                    "the owner daemon did not accept the worker report; retry later",
                ));
            }
        }
        let receipt = match super::super::report::save_receipt(&self.store, peer, op, payload) {
            Ok(receipt) => receipt,
            Err(reply) => return *reply,
        };
        let updated = self
            .load_coordinator_logged(report.attempt)
            .unwrap_or(previous.clone());
        if previous.parent.is_none() && super::super::report::should_wake(&previous, report) {
            let mut marked = updated;
            super::super::report::publish_wake(&marked, &report.status, report.report.as_deref());
            marked.wake_sent = true;
            self.save_logged(&marked);
        }
        SpawnReply::Receipt(receipt)
    }

    /// Remember a nested child spawned by a hosted parent on this daemon so
    /// its host can replay, await, stop and wake the parent for it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn remember_nested_child(
        &self,
        parent_session: &SessionKey,
        owner: DaemonId,
        host_label: &str,
        label: &str,
        prompt: &str,
        model: Option<String>,
        effort: Option<String>,
        budget: Envelope,
        child: &ChildSpawned,
    ) -> Result<()> {
        if self
            .store
            .load_seat_logged(child.attempt.seat, child.attempt.generation)
            .is_some()
        {
            return Ok(());
        }
        let seat = CoordinatorSeat {
            attempt: child.attempt,
            coordinator: parent_session.clone(),
            peer: owner,
            host_label: host_label.to_owned(),
            address: child.address.clone(),
            workspace: child.workspace.clone(),
            model: String::new(),
            executor: Some(child.session.clone()),
            parent: None,
            state: RemoteState::Committed,
            prepare_op: fresh_op(),
            commit_op: fresh_op(),
            stop_op: None,
            reported_status: None,
            report: None,
            credit: None,
            parent_credit: None,
            credit_sent: true,
            proof: Vec::new(),
            isolation: None,
            lease_length_ms: jcode_federation_types::spawn::LEASE_LENGTH_MS,
            last_lease_ms: None,
            stop_requested_ms: None,
            prepare: PrepareRequest {
                attempt: child.attempt,
                coordinator: parent_session.clone(),
                model,
                effort,
                workspace: Some(child.workspace.clone()),
                budget,
                label: Some(label.to_owned()),
            },
            prompt: prompt.to_owned(),
            label: Some(label.to_owned()),
            wake_sent: false,
        };
        self.save(&seat)
    }

    /// Relay a stop for a nested child from the daemon hosting its parent.
    /// Only that parent host may use this path.
    pub(crate) async fn handle_relayed_stop(
        &self,
        peer: DaemonId,
        op: OpId,
        payload: jcode_federation_types::Digest,
        request: &StopRequest,
    ) -> SpawnReply {
        if let Ok(Some(existing)) = self.store.receipt(peer, op) {
            return if existing.payload == payload {
                SpawnReply::Receipt(existing)
            } else {
                SpawnReply::Refused(SpawnRefusal::new(
                    SpawnRefusalKind::OpConflict,
                    "this operation ID was used with a different payload",
                ))
            };
        }
        let Some(seat) = self.load_coordinator_logged(request.attempt) else {
            return SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::NotVisible,
                "no such coordinator seat here",
            ));
        };
        let Some(parent_id) = seat.parent else {
            return SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::NotVisible,
                "this peer does not own a nested seat here",
            ));
        };
        let Some(SeatBody::Coordinator(parent)) = self.store.current_seat_logged(parent_id) else {
            return SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::NotVisible,
                "the parent seat is not here",
            ));
        };
        if parent.peer != peer {
            return SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::NotVisible,
                "this peer does not host the parent seat",
            ));
        }
        let Ok(_lifecycle) = self.lifecycle.try_lock() else {
            return SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::Unavailable,
                "a stop is already in progress for this seat",
            ));
        };
        let Some(outcome) = self
            .stop_subtree_locked(
                seat.coordinator.as_str(),
                &seat.address,
                super::super::now_ms(),
            )
            .await
        else {
            return SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::NotVisible,
                "this peer is not allowed to stop that child",
            ));
        };
        drop(_lifecycle);
        if !outcome.stopped {
            return SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::Unavailable,
                "the stop is pending on the worker host",
            ));
        }
        let current = self
            .load_coordinator_logged(request.attempt)
            .unwrap_or(seat.clone());
        let sessions = current
            .proof
            .iter()
            .flat_map(|proof| proof.sessions.clone())
            .collect();
        let report = StopReport {
            attempt: current.attempt,
            seat: current.attempt.seat,
            sessions,
            best_effort: true,
        };
        let receipt = SpawnReceipt {
            op,
            payload,
            outcome: SpawnOutcome::Stopped(report),
        };
        if let Err(error) = self
            .store
            .commit(|tx| self.store.save_receipt(tx, peer, &receipt))
        {
            crate::logging::warn(&format!("federation spawn relay stop receipt: {error:#}"));
            return SpawnReply::Refused(SpawnRefusal::new(
                SpawnRefusalKind::Unavailable,
                "could not store the stop receipt",
            ));
        }
        SpawnReply::Receipt(receipt)
    }

    /// Stop every remote seat whose local owner session is in `sessions`.
    /// Used after a local subtree stop, including hosted-parent proxies.
    pub(crate) async fn stop_owned_by_sessions(
        &self,
        sessions: &std::collections::HashSet<String>,
        now_ms: u64,
    ) {
        let Ok(seats) = self.coordinator_seats() else {
            return;
        };
        for seat in seats.values() {
            if !sessions.contains(seat.coordinator.as_str()) {
                continue;
            }
            if matches!(seat.state, RemoteState::Stopped | RemoteState::Failed) {
                continue;
            }
            if let Some(outcome) = self
                .stop_subtree(seat.coordinator.as_str(), &seat.address, now_ms)
                .await
                && !outcome.stopped
            {
                crate::logging::debug(&format!(
                    "federation spawn stop for stopped owner {}: {}",
                    seat.coordinator, outcome.message
                ));
            }
        }
    }
}
