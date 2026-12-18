use std::{collections::BTreeSet, sync::Arc, time::Duration};

use anyhow::{Result, anyhow};
use tokio::task::JoinSet;

use super::super::{
    request::Outbox,
    wire::{
        DaemonId, OpId, RefusalKind, Reply, Request, SeatId,
        roster::{RosterReply, RosterRequest, SeatLifecycle, StopSeat},
    },
};
use super::record::Observed;
use super::{Phase, Roster, SeatRecord, StopIntent, matching_mut};
use crate::server::ServerHandles;

pub(in crate::server) type HostedStop =
    fn(&ServerHandles, String) -> futures::future::BoxFuture<'static, Result<Vec<String>>>;

pub(in crate::server) enum StopAcceptance {
    Pending { host: String },
    Confirmed,
}

#[derive(PartialEq, Eq)]
enum Work {
    Remote { peer: DaemonId, request: StopSeat },
    Local(StopSeat),
}

impl Work {
    fn seat(&self) -> SeatId {
        match self {
            Self::Remote { request, .. } | Self::Local(request) => request.binding.seat,
        }
    }
}

impl Roster {
    pub(super) fn stop_from(
        &self,
        requester: &str,
        target: &str,
    ) -> Option<Result<StopAcceptance>> {
        let seat_id = match target.strip_prefix("seat:").map(str::parse::<OpId>) {
            Some(Ok(id)) => Some(SeatId(id)),
            Some(Err(error)) => return Some(Err(error.into())),
            None => None,
        };
        self.seats.access(|seats| {
            let seat = seats.values_mut().find(|seat| match &seat.phase {
                Phase::Observe { .. } => {
                    seat.binding.wire.coordinator.as_str() == requester
                        && (Some(seat.binding.wire.seat) == seat_id
                            || seat.binding.address.to_string() == target)
                }
                Phase::Execute(_) => {
                    seat.binding.local_viewer.as_str() == requester
                        && Some(seat.binding.wire.seat) == seat_id
                }
            })?;
            let op = OpId::from_bytes(uuid::Uuid::new_v4().into_bytes());
            if let Phase::Execute(hosted) = &mut seat.phase {
                if hosted
                    .latest()
                    .is_some_and(|event| matches!(event.lifecycle, SeatLifecycle::Stopped { .. }))
                {
                    return Some(Ok(StopAcceptance::Confirmed));
                }
                return Some(
                    self.queue_host_stop(&seat.binding, hosted, op)
                        .map(|()| StopAcceptance::Pending {
                            host: "local".into(),
                        })
                        .map_err(|error| anyhow!(error.detail)),
                );
            }
            let Phase::Observe { projection, stop } = &mut seat.phase else {
                unreachable!()
            };
            if projection
                .view(std::time::Instant::now())
                .latest
                .is_some_and(|event| matches!(event.lifecycle, SeatLifecycle::Stopped { .. }))
            {
                return Some(Ok(StopAcceptance::Confirmed));
            }
            let acceptance = StopAcceptance::Pending {
                host: seat.binding.address.host().to_owned(),
            };
            if let Some(intent) = stop {
                return Some(match intent {
                    StopIntent::Refused(detail) => Err(anyhow!("{detail}")),
                    StopIntent::Pending(_) | StopIntent::Accepted => Ok(acceptance),
                    StopIntent::Unconfirmed(detail) => Err(anyhow!("{detail}")),
                });
            }
            let pending = Some(StopIntent::Pending(op));
            Some(
                SeatRecord::Observe(Observed {
                    checkpoint: projection.checkpoint(),
                    stop: pending.clone(),
                })
                .save(&self.dir, &seat.binding)
                .map(|()| {
                    *stop = pending;
                    acceptance
                }),
            )
        })
    }

    fn stop_work(&self) -> Vec<Work> {
        self.seats.access(|seats| {
            seats
                .values()
                .filter_map(|seat| {
                    let make = |op| StopSeat {
                        op,
                        binding: seat.binding.wire.clone(),
                    };
                    match &seat.phase {
                        Phase::Observe {
                            stop: Some(StopIntent::Pending(op)),
                            ..
                        } => Some(Work::Remote {
                            peer: seat.binding.peer,
                            request: make(*op),
                        }),
                        Phase::Execute(hosted) => hosted.pending().map(|op| Work::Local(make(op))),
                        _ => None,
                    }
                })
                .collect()
        })
    }

    fn note_stop_reply(&self, peer: DaemonId, request: &StopSeat, next: StopIntent) -> Result<()> {
        self.seats.access(|seats| {
            let Some(seat) = matching_mut(seats, peer, &request.binding) else {
                return Ok(());
            };
            let Phase::Observe { projection, stop } = &mut seat.phase else {
                return Ok(());
            };
            if stop.as_ref() != Some(&StopIntent::Pending(request.op)) {
                return Ok(());
            }
            let next = Some(next);
            SeatRecord::Observe(Observed {
                checkpoint: projection.checkpoint(),
                stop: next.clone(),
            })
            .save(&self.dir, &seat.binding)?;
            *stop = next;
            Ok(())
        })
    }
}

#[derive(Default)]
pub(super) struct StopJobs {
    running: BTreeSet<SeatId>,
    jobs: JoinSet<SeatId>,
}

impl StopJobs {
    pub(super) fn tick(
        &mut self,
        roster: &Arc<Roster>,
        handles: &ServerHandles,
        stop_hosted: HostedStop,
        requests: &Outbox,
    ) {
        while let Some(done) = self.jobs.try_join_next() {
            match done {
                Ok(id) => {
                    self.running.remove(&id);
                }
                Err(error) => {
                    crate::logging::error(&format!("federation roster stop task: {error}"))
                }
            }
        }
        for work in roster.stop_work() {
            let id = work.seat();
            if !self.running.insert(id) {
                continue;
            }
            let roster = Arc::clone(roster);
            let handles = handles.clone();
            let requests = requests.clone();
            self.jobs.spawn(async move {
                run_stop(&roster, &handles, work, stop_hosted, requests).await;
                id
            });
        }
    }
}

async fn run_stop(
    roster: &Roster,
    handles: &ServerHandles,
    work: Work,
    stop_hosted: HostedStop,
    requests: Outbox,
) {
    let mut pause = Duration::from_millis(250);
    loop {
        let pending = roster
            .stop_work()
            .into_iter()
            .any(|current| current == work);
        if !pending {
            return;
        }
        let result = match &work {
            Work::Local(request) => execute_stop(roster, handles, request, stop_hosted).await,
            Work::Remote { peer, request } => send_stop(roster, *peer, request, &requests).await,
        };
        match result {
            Ok(()) => return,
            Err(error) => {
                crate::logging::debug(&format!("federation roster stop retry: {error:#}"))
            }
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(Duration::from_secs(5));
    }
}

async fn execute_stop(
    roster: &Roster,
    handles: &ServerHandles,
    request: &StopSeat,
    stop_hosted: HostedStop,
) -> Result<()> {
    let stopped = stop_hosted(handles, request.binding.executor.as_str().to_owned()).await?;
    roster.record_local_completion(&stopped)
}

async fn send_stop(
    roster: &Roster,
    peer: DaemonId,
    request: &StopSeat,
    requests: &Outbox,
) -> Result<()> {
    let frame = Request::Roster(RosterRequest::Stop(request.clone()));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let answer = requests.request(peer, frame, deadline).await?;
    let disposition = match answer {
        Reply::Roster(RosterReply::StopAccepted) => StopIntent::Accepted,
        Reply::Refused(refusal) if refusal.kind == RefusalKind::Unavailable => {
            return Err(anyhow!(refusal.detail));
        }
        Reply::Refused(refusal) => StopIntent::Refused(refusal.detail),
        other => StopIntent::Refused(format!("unexpected roster stop reply: {other:?}")),
    };
    roster.note_stop_reply(peer, request, disposition)
}
