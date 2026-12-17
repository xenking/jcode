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
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};

use super::wire::{
    Cursor, DaemonId, Refusal, RefusalKind, Reply, SeatId,
    roster::{RosterReply, RosterRequest, SeatBinding, SeatLifecycle},
};
use bindings::{Binding, Role};
use hosted::HostedSeat;
use projection::Projection;
pub use projection::{PULSE_INTERVAL, PathKind};
pub(super) use publication::start;
pub(in crate::server) use publication::stop_from;
use record::{Hosted, SeatRecord, StopIntent};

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

pub struct Roster {
    dir: PathBuf,
    seats: Mutex<BTreeMap<SeatId, Seat>>,
}

impl Roster {
    pub(super) fn new(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            dir,
            seats: Mutex::default(),
        })
    }

    pub(super) fn refresh_bindings(&self) -> Result<()> {
        let bindings =
            bindings::read(&self.dir.join("roster-seats")).inspect_err(|_| self.seats().clear())?;
        let mut seats = self.seats();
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
    }

    pub fn subscriptions(&self) -> Vec<(DaemonId, SeatBinding)> {
        self.seats()
            .values()
            .filter(|seat| seat.binding.role == Role::Observe)
            .map(|seat| (seat.binding.peer, seat.binding.wire.clone()))
            .collect()
    }

    pub fn cursor(&self, peer: DaemonId, binding: &SeatBinding) -> Option<Cursor> {
        let seats = self.seats();
        let seat = matching(&seats, peer, binding)?;
        match &seat.phase {
            Phase::Observe { projection, .. } => Some(projection.applied()),
            Phase::Execute(_) => None,
        }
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
        let mut seats = self.seats();
        let seat = matching_mut(&mut seats, peer, binding).context("roster binding changed")?;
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

    fn seats(&self) -> MutexGuard<'_, BTreeMap<SeatId, Seat>> {
        self.seats.lock().unwrap_or_else(PoisonError::into_inner)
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
