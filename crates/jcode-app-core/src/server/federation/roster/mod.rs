mod bindings;
mod hosted;
mod projection;
mod publication;
mod record;
mod stop;
#[cfg(test)]
mod tests;

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};

use super::wire::{
    Cursor, DaemonId, OpId, Refusal, RefusalKind, Reply, SeatId,
    roster::{RosterReply, RosterRequest, SeatBinding, SeatLifecycle},
};
use bindings::{Binding, Role};
use hosted::HostedSeat;
use projection::Projection;
pub use projection::{PULSE_INTERVAL, PathKind};
#[cfg(test)]
pub(in crate::server) use publication::activate_test;
pub(super) use publication::start;
pub(in crate::server) use publication::{
    observe_rows_snapshot, publish_local_stop, rows_for, rows_snapshot, stop_response,
};
use record::{Hosted, SeatRecord, StopIntent};
pub(in crate::server) use stop::HostedStop;
use stop::StopAcceptance;

#[cfg(test)]
pub(in crate::server) fn note_hosted_phase_test(
    roster: &Roster,
    id: SeatId,
    phase: SeatLifecycle,
) -> Result<()> {
    roster.note_hosted_phase(id, phase)
}

enum Phase {
    Observe {
        projection: Projection,
        stop: Option<StopIntent>,
    },
    Execute(HostedSeat),
}

struct Seat {
    binding: Binding,
    phase: Phase,
}

#[derive(Default)]
struct SeatTable(Mutex<BTreeMap<SeatId, Seat>>);

impl SeatTable {
    fn access<T>(&self, visit: impl FnOnce(&mut BTreeMap<SeatId, Seat>) -> T) -> T {
        let mut seats = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        visit(&mut seats)
    }
}

pub struct Roster {
    dir: PathBuf,
    seats: SeatTable,
    claims: Mutex<BTreeMap<(DaemonId, OpId), SeatId>>,
}

impl Roster {
    pub(super) fn new(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            claims: Mutex::new(record::load_stop_claims(&dir)),
            dir,
            seats: SeatTable::default(),
        })
    }

    pub(super) fn refresh_bindings(&self) -> Result<()> {
        let bindings = bindings::read(&self.dir.join("roster-seats"))
            .inspect_err(|_| self.seats.access(BTreeMap::clear))?;
        self.seats.access(|seats| {
            seats.retain(|id, seat| {
                bindings.get(id).is_some_and(|next| {
                    next.wire == seat.binding.wire
                        && next.role == seat.binding.role
                        && next.peer == seat.binding.peer
                })
            });
            for (id, binding) in bindings {
                if let Some(seat) = seats.get_mut(&id) {
                    seat.binding = binding;
                    continue;
                }
                let phase = match SeatRecord::open(&self.dir, &binding)? {
                    SeatRecord::Observe(saved) => Phase::Observe {
                        projection: Projection::new(saved.checkpoint),
                        stop: saved.stop,
                    },
                    SeatRecord::Execute(saved) => Phase::Execute(HostedSeat::new(saved)),
                };
                seats.insert(id, Seat { binding, phase });
            }
            Ok(())
        })
    }

    pub(in crate::server) fn note_spawn_stop(&self, seat: SeatId, op: OpId) -> Result<()> {
        self.seats.access(|seats| {
            let Some(seat) = seats.get_mut(&seat) else {
                return Ok(());
            };
            let Phase::Observe { projection, stop } = &mut seat.phase else {
                return Ok(());
            };
            let next = Some(StopIntent::Pending(op));
            SeatRecord::Observe(record::Observed {
                checkpoint: projection.checkpoint(),
                stop: next.clone(),
            })
            .save(&self.dir, &seat.binding)?;
            *stop = next;
            Ok(())
        })
    }

    pub(in crate::server) fn note_spawn_unconfirmed(
        &self,
        seat: SeatId,
        detail: String,
    ) -> Result<()> {
        self.seats.access(|seats| {
            let Some(seat) = seats.get_mut(&seat) else {
                return Ok(());
            };
            let Phase::Observe { projection, stop } = &mut seat.phase else {
                return Ok(());
            };
            let next = Some(StopIntent::Unconfirmed(detail));
            SeatRecord::Observe(record::Observed {
                checkpoint: projection.checkpoint(),
                stop: next.clone(),
            })
            .save(&self.dir, &seat.binding)?;
            *stop = next;
            Ok(())
        })
    }

    pub(in crate::server) fn clear_spawn_stop(&self, seat: SeatId) -> Result<()> {
        self.seats.access(|seats| {
            let Some(seat) = seats.get_mut(&seat) else {
                return Ok(());
            };
            let Phase::Observe { projection, stop } = &mut seat.phase else {
                return Ok(());
            };
            if stop.is_none() {
                return Ok(());
            }
            SeatRecord::Observe(record::Observed {
                checkpoint: projection.checkpoint(),
                stop: None,
            })
            .save(&self.dir, &seat.binding)?;
            *stop = None;
            Ok(())
        })
    }

    pub(in crate::server) fn mark_spawn_phase(
        &self,
        seat: SeatId,
        phase: SeatLifecycle,
    ) -> Result<bool> {
        self.note_hosted_phase_checked(seat, phase)
    }

    pub fn subscriptions(&self) -> Vec<(DaemonId, SeatBinding)> {
        self.seats.access(|seats| {
            seats
                .values()
                .filter(|seat| seat.binding.role == Role::Observe)
                .map(|seat| (seat.binding.peer, seat.binding.wire.clone()))
                .collect()
        })
    }

    pub fn cursor(&self, peer: DaemonId, binding: &SeatBinding) -> Option<Cursor> {
        self.seats.access(|seats| {
            let seat = matching(seats, peer, binding)?;
            match &seat.phase {
                Phase::Observe { projection, .. } => Some(projection.applied()),
                Phase::Execute(_) => None,
            }
        })
    }

    /// Whether a stop already sent by `peer` claims `op` on one of its hosted seats.
    pub fn uses_stop_op(&self, peer: DaemonId, op: OpId) -> bool {
        self.seats.access(|seats| {
            seats.values().any(|seat| {
                seat.binding.peer == peer
                    && matches!(&seat.phase, Phase::Execute(hosted) if hosted.uses_op(op))
            }) || self
                .claims
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains_key(&(peer, op))
        })
    }

    fn note_stop_claim(&self, peer: DaemonId, seat: SeatId, op: OpId) {
        self.claims
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((peer, op), seat);
    }

    /// Only callers holding the authenticated event stream stamp observation.
    /// Returns true while a snapshot is needed to close an outstanding gap.
    pub fn ingest(
        &self,
        peer: DaemonId,
        binding: &SeatBinding,
        reply: RosterReply,
        path: PathKind,
    ) -> Result<bool> {
        self.seats.access(|seats| {
            let seat = matching_mut(seats, peer, binding).context("roster binding changed")?;
            let Phase::Observe { projection, stop } = &mut seat.phase else {
                anyhow::bail!("roster seat is not observed here");
            };
            let mut next = projection.clone();
            let now = Instant::now();
            let wall_ms = wall_ms();
            match reply {
                RosterReply::Pulse { head } => next.pulse(head, now, wall_ms, path),
                RosterReply::Event(event) => {
                    next.contact(event.cursor, now, wall_ms, path);
                    next.event(event);
                }
                RosterReply::Snapshot {
                    latest: Some(event),
                } => next.snapshot(event),
                RosterReply::Snapshot { latest: None } => {}
                RosterReply::StopAccepted => {
                    anyhow::bail!("unexpected stop acceptance in roster stream")
                }
            }
            let view = next.view(now);
            let next_stop = if view
                .latest
                .is_some_and(|event| matches!(event.lifecycle, SeatLifecycle::Stopped { .. }))
            {
                None
            } else {
                stop.clone()
            };
            if projection.applied() != next.applied()
                || (projection.view(now).last_seen_unix_ms.is_none()
                    && view.last_seen_unix_ms.is_some())
            {
                SeatRecord::Observe(record::Observed {
                    checkpoint: next.checkpoint(),
                    stop: next_stop.clone(),
                })
                .save(&self.dir, &seat.binding)?;
            }
            *projection = next;
            *stop = next_stop;
            Ok(view.gap.is_some())
        })
    }

    pub(super) fn handle(&self, peer: DaemonId, request: RosterRequest) -> Reply {
        let result = match request {
            RosterRequest::Subscribe { .. } => Err(Refusal::new(
                RefusalKind::Unsupported,
                "roster subscribe opens an event stream",
            )),
            RosterRequest::Snapshot { binding } => self
                .hosted_event(peer, &binding)
                .map(|latest| RosterReply::Snapshot { latest }),
            RosterRequest::Stop(request) => self.receive_stop(peer, request),
        };
        match result {
            Ok(reply) => Reply::Roster(reply),
            Err(refusal) => Reply::Refused(refusal),
        }
    }
}

fn matching<'a>(
    seats: &'a BTreeMap<SeatId, Seat>,
    peer: DaemonId,
    binding: &SeatBinding,
) -> Option<&'a Seat> {
    seats
        .get(&binding.seat)
        .filter(|seat| seat.binding.peer == peer && seat.binding.wire == *binding)
}

fn matching_mut<'a>(
    seats: &'a mut BTreeMap<SeatId, Seat>,
    peer: DaemonId,
    binding: &SeatBinding,
) -> Option<&'a mut Seat> {
    seats
        .get_mut(&binding.seat)
        .filter(|seat| seat.binding.peer == peer && seat.binding.wire == *binding)
}

fn wall_ms() -> Option<u64> {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => Some(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)),
        Err(error) => {
            crate::logging::warn(&format!("federation roster observer clock: {error}"));
            None
        }
    }
}
