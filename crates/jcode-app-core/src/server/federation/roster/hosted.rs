use std::collections::VecDeque;
use tokio::sync::broadcast;

use super::super::wire::{
    Cursor, DaemonId, OpId, Refusal, RefusalKind, SeatId,
    roster::{RosterReply, SeatBinding, SeatEvent, SeatLifecycle, StopProof, StopSeat},
};
use super::{Hosted, Phase, Roster, SeatRecord, matching, matching_mut};

const RECENT_EVENTS: usize = 128;

pub(super) struct HostedSeat {
    record: Hosted,
    recent: VecDeque<SeatEvent>,
    live: broadcast::Sender<SeatEvent>,
    needs_sample: bool,
}

impl HostedSeat {
    pub(super) fn new(record: Hosted) -> Self {
        let needs_sample = record
            .latest
            .is_some_and(|event| !matches!(event.lifecycle, SeatLifecycle::Stopped { .. }));
        Self {
            recent: record.latest.iter().copied().collect(),
            live: broadcast::channel(RECENT_EVENTS).0,
            record,
            needs_sample,
        }
    }

    pub(super) fn latest(&self) -> Option<SeatEvent> {
        self.record.latest.filter(|_| !self.needs_sample)
    }

    pub(super) fn pending(&self) -> Option<OpId> {
        self.record.pending
    }

    pub(super) fn uses_op(&self, op: OpId) -> bool {
        self.record.claims.contains(&op)
            || self.record.pending == Some(op)
            || self.record.latest.is_some_and(|event| {
                matches!(event.lifecycle, SeatLifecycle::Stopped { proof } if proof.op == op)
            })
    }

    fn commit(&mut self, next: Hosted) {
        if let Some(event) = next
            .latest
            .filter(|event| Some(*event) != self.record.latest)
        {
            if self.recent.len() == RECENT_EVENTS {
                self.recent.pop_front();
            }
            self.recent.push_back(event);
            if self.live.receiver_count() > 0 && self.live.send(event).is_err() {
                crate::logging::debug("federation roster subscriber detached during publication");
            }
        }
        self.record = next;
    }
}

impl Roster {
    pub fn hosted_event(
        &self,
        peer: DaemonId,
        binding: &SeatBinding,
    ) -> Result<Option<SeatEvent>, Refusal> {
        self.seats.access(
            |seats| match matching(seats, peer, binding).map(|seat| &seat.phase) {
                Some(Phase::Execute(host)) if host.needs_sample => Err(not_sampled()),
                Some(Phase::Execute(state)) => Ok(state.latest()),
                _ => Err(not_hosted()),
            },
        )
    }

    pub fn hosted_events(
        &self,
        peer: DaemonId,
        binding: &SeatBinding,
        after: Cursor,
    ) -> Result<(Vec<SeatEvent>, broadcast::Receiver<SeatEvent>), Refusal> {
        self.seats.access(|seats| {
            let Some(Phase::Execute(host)) = matching(seats, peer, binding).map(|seat| &seat.phase)
            else {
                return Err(not_hosted());
            };
            if host.needs_sample {
                return Err(not_sampled());
            }
            let replay = host
                .recent
                .iter()
                .filter(|event| event.cursor > after)
                .copied()
                .collect();
            Ok((replay, host.live.subscribe()))
        })
    }

    pub(super) fn receive_stop(
        &self,
        peer: DaemonId,
        request: StopSeat,
    ) -> Result<RosterReply, Refusal> {
        self.seats.access(|seats| {
            let claimed_elsewhere = self
                .claims
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&(peer, request.op))
                .is_some_and(|seat| *seat != request.binding.seat)
                || seats.values().any(|seat| {
                    seat.binding.peer == peer
                        && seat.binding.wire.seat != request.binding.seat
                        && matches!(&seat.phase, Phase::Execute(hosted) if hosted.uses_op(request.op))
                });
            if claimed_elsewhere {
                return Err(Refusal::new(
                    RefusalKind::OpConflict,
                    "this operation ID was used with a different payload",
                ));
            }
            let seat = matching_mut(seats, peer, &request.binding).ok_or_else(not_hosted)?;
            let Phase::Execute(state) = &mut seat.phase else {
                return Err(not_hosted());
            };
            self.queue_host_stop(&seat.binding, state, request.op)?;
            Ok(RosterReply::StopAccepted)
        })
    }

    pub(super) fn queue_host_stop(
        &self,
        binding: &super::Binding,
        state: &mut HostedSeat,
        op: OpId,
    ) -> Result<(), Refusal> {
        let event = state.latest().ok_or_else(|| {
            Refusal::new(
                RefusalKind::Unavailable,
                "executor session is not yet visible here",
            )
        })?;
        if state.pending().is_some() || matches!(event.lifecycle, SeatLifecycle::Stopped { .. }) {
            if !state.record.claims.contains(&op) {
                let mut next = state.record.clone();
                next.claims.insert(op);
                SeatRecord::Execute(next.clone())
                    .save(&self.dir, binding)
                    .map_err(unavailable)?;
                state.commit(next);
            }
            self.note_stop_claim(binding.peer, binding.wire.seat, op);
            return Ok(());
        }
        let mut next = Hosted {
            pending: Some(op),
            ..state.record.clone()
        };
        next.claims.insert(op);
        SeatRecord::Execute(next.clone())
            .save(&self.dir, binding)
            .map_err(unavailable)?;
        state.commit(next);
        self.note_stop_claim(binding.peer, binding.wire.seat, op);
        Ok(())
    }

    pub(super) fn hosts(&self) -> Vec<(SeatBinding, bool)> {
        self.seats.access(|seats| {
            seats
                .values()
                .filter_map(|seat| match &seat.phase {
                    Phase::Execute(hosted) => match hosted.latest() {
                        Some(event) if matches!(event.lifecycle, SeatLifecycle::Stopped { .. }) => {
                            None
                        }
                        latest => Some((seat.binding.wire.clone(), latest.is_some())),
                    },
                    _ => None,
                })
                .collect()
        })
    }

    pub(super) fn host_for_session(&self, session: &str) -> Option<SeatId> {
        self.seats.access(|seats| {
            seats.values().find_map(|seat| {
                (seat.binding.role == super::Role::Execute
                    && seat.binding.wire.executor.as_str() == session)
                    .then_some(seat.binding.wire.seat)
            })
        })
    }

    pub(super) fn note_hosted_phase(&self, id: SeatId, phase: SeatLifecycle) -> anyhow::Result<()> {
        self.note_hosted_phase_checked(id, phase).map(|_| ())
    }

    pub(super) fn note_hosted_phase_checked(
        &self,
        id: SeatId,
        phase: SeatLifecycle,
    ) -> anyhow::Result<bool> {
        self.seats.access(|seats| {
            let Some(seat) = seats.get_mut(&id) else {
                return Ok(false);
            };
            let Phase::Execute(state) = &mut seat.phase else {
                return Ok(false);
            };
            let mut next = state.record.clone();
            if next.phase(phase) {
                SeatRecord::Execute(next.clone()).save(&self.dir, &seat.binding)?;
                if state.needs_sample {
                    state.recent.clear();
                }
                state.commit(next);
            }
            state.needs_sample = false;
            Ok(true)
        })
    }

    pub(super) fn record_local_completion(&self, sessions: &[String]) -> anyhow::Result<()> {
        self.seats.access(|seats| {
            let mut failed = Vec::new();
            for seat in seats.values_mut() {
                let Phase::Execute(state) = &mut seat.phase else {
                    continue;
                };
                if !sessions
                    .iter()
                    .any(|session| session == seat.binding.wire.executor.as_str())
                {
                    continue;
                }
                let op = state
                    .pending()
                    .unwrap_or_else(|| OpId::from_bytes(uuid::Uuid::new_v4().into_bytes()));
                let mut next = Hosted {
                    pending: None,
                    ..state.record.clone()
                };
                if !next.phase(SeatLifecycle::Stopped {
                    proof: StopProof { op },
                }) {
                    continue;
                }
                match SeatRecord::Execute(next.clone()).save(&self.dir, &seat.binding) {
                    Ok(()) => {
                        if state.needs_sample {
                            state.recent.clear();
                        }
                        state.commit(next);
                        state.needs_sample = false;
                    }
                    Err(error) => {
                        failed.push(format!("seat {}: {error:#}", seat.binding.wire.seat.0))
                    }
                }
            }
            anyhow::ensure!(failed.is_empty(), "{}", failed.join("; "));
            Ok(())
        })
    }
}

fn not_sampled() -> Refusal {
    Refusal::new(
        RefusalKind::Unavailable,
        "executor has not recovered this seat's status yet",
    )
}

fn not_hosted() -> Refusal {
    Refusal::new(
        RefusalKind::NotVisible,
        "no matching executor binding for this coordinator",
    )
}

fn unavailable(error: anyhow::Error) -> Refusal {
    crate::logging::warn(&format!("federation roster stop persistence: {error:#}"));
    Refusal::new(RefusalKind::Unavailable, "could not persist stop request")
}
