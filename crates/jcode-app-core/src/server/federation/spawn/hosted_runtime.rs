//! The real daemon implementation of W's worker runtime.

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::Result;
use jcode_federation_types::offers::{PlacementRefusal, ResolvedPlacement};
use jcode_federation_types::{DaemonId, OpId, SessionKey};
use jcode_message_types::SpeedMode;
use jcode_session_types::{SpawnGrant, SpawnLimits, SpawnModelPolicy, WorkerIsolation};

use super::hosted::WorkerRuntime;
use super::store::HostSeat;
use super::write_roster_line;
use crate::server::ServerHandles;
use crate::server::harness_listener::federation::offers::Offers;
use crate::server::harness_listener::federation::roster::Roster;
use crate::server::live_turn::{
    LiveTurnSwarmContext, idle_live_agent, spawn_live_turn, wake_input,
};
use crate::server::premium_spawn::PreparedSwarmWorker;
use crate::server::spawn_model_selection::SwarmSpawnSelection;
use jcode_federation_types::roster::{SeatLifecycle, StopProof};

pub(super) struct RealRuntime {
    home: PathBuf,
    handles: ServerHandles,
    roster: Arc<Roster>,
    offers: Arc<Offers>,
}

impl RealRuntime {
    pub(super) fn new(
        home: PathBuf,
        handles: ServerHandles,
        roster: Arc<Roster>,
        offers: Arc<Offers>,
    ) -> Self {
        Self {
            home,
            handles,
            roster,
            offers,
        }
    }
}

impl WorkerRuntime for RealRuntime {
    fn confirm_placement(&self, placement: &ResolvedPlacement) -> Result<(), PlacementRefusal> {
        self.offers.check_placement(placement)
    }

    fn ensure_session(&self, seat: &HostSeat, session: &SessionKey, _prompt: &str) -> Result<()> {
        tokio::runtime::Handle::current().block_on(async {
            if self.handles.sessions.get(session.as_str()).await.is_some() {
                return Ok(());
            }
            let selection = SwarmSpawnSelection {
                model: Some(seat.model.clone()),
                provider_key: Some(seat.route_provider.clone()).filter(|key| !key.is_empty()),
                route_api_method: Some(seat.api_method.clone()).filter(|method| !method.is_empty()),
                allow_account_failover: false,
            };
            let mut prepared = PreparedSwarmWorker::resolve(
                self.handles.provider.as_ref(),
                selection,
                seat.effort.as_deref().unwrap_or("low"),
                SpeedMode::Standard,
            )?;
            // A hosted seat cannot spawn; its coordinator owns every spawn.
            // Pin the exact offered route and carry the resolved tool set and
            // runtime grant into the worker's own budget ledger.
            let route = prepared
                .provider_key
                .clone()
                .unwrap_or_else(|| prepared.provider.name().to_string());
            let effort = prepared.effort.clone();
            prepared.grant = hosted_seat_grant(seat, &route, &prepared.model, effort.as_deref());
            prepared.profile = None;
            prepared.isolation = WorkerIsolation::Shared;
            let created = crate::server::headless::create_headless_session(
                &self.handles.sessions,
                &self.handles.session_id,
                &self.handles.provider,
                Some(std::path::Path::new(&seat.workspace)),
                &self.handles.swarm_state.members,
                &self.handles.swarm_state.swarms_by_id,
                &self.handles.soft_interrupt_queues,
                false,
                Some(prepared),
                None,
                Some(seat.coordinator.to_string()),
                true,
                crate::server::headless::HeadlessMemoryScope::RealProject,
                Some(session.to_string()),
            )
            .await?;
            anyhow::ensure!(
                created.session_id == session.as_str(),
                "the executor created session {} instead of {}",
                created.session_id,
                session
            );
            Ok::<_, anyhow::Error>(())
        })
    }

    fn stop_tree(&self, session: &SessionKey, _subtree: bool) -> Result<Vec<SessionKey>> {
        let stopped = tokio::runtime::Handle::current().block_on(
            crate::server::comm_session::stop_federated_seat(&self.handles, session.as_str()),
        )?;
        Ok(stopped
            .into_iter()
            .filter_map(|session| match session.parse() {
                Ok(key) => Some(key),
                Err(error) => {
                    crate::logging::warn(&format!("federation spawn stopped session id: {error}"));
                    None
                }
            })
            .collect())
    }

    fn write_execute_binding(&self, seat: &HostSeat) {
        let Some(session) = &seat.session else {
            return;
        };
        let line = format!(
            "execute {} {} {} {} {}",
            seat.attempt.seat.0,
            seat.coordinator,
            session,
            seat.coordinator_daemon,
            seat.coordinator_address
        );
        write_roster_line(&self.home, &seat.attempt.seat.0.to_string(), line);
        // W's own link so the worker can address its coordinator.
        if let (Ok(local), Ok(address)) = (
            session.as_str().parse::<SessionKey>(),
            seat.coordinator_address
                .parse::<super::super::RemoteAddress>(),
        ) {
            let link = super::super::Link {
                local,
                address,
                daemon: seat.coordinator_daemon,
                remote: seat.coordinator.clone(),
            };
            let path = self.home.join("federation").join("links");
            let existing = super::load_links(&self.home);
            if existing.outbound(link.local.as_str(), &link.address) != Some(&link) {
                if let Err(error) = super::super::Links::unlink(&path, &link.local, &link.address) {
                    crate::logging::debug(&format!("federation spawn link replace: {error:#}"));
                }
                if let Err(error) = super::super::Links::link(&path, link) {
                    crate::logging::warn(&format!("federation spawn link write: {error:#}"));
                }
            }
        }
    }

    fn bind_budget(&self, seat: &HostSeat, session: &SessionKey, root: DaemonId) -> Result<()> {
        super::super::budget::spawn_bind(&self.home, seat.attempt.seat, session.as_str(), root)
    }

    fn roster_waiting(&self, seat: &HostSeat, _restart: bool) -> bool {
        match self
            .roster
            .mark_spawn_phase(seat.attempt.seat, SeatLifecycle::Waiting)
        {
            Ok(true) => true,
            Ok(false) => false,
            Err(error) => {
                crate::logging::warn(&format!("federation spawn roster phase: {error:#}"));
                true
            }
        }
    }

    fn roster_stopped(&self, seat: &HostSeat, op: OpId) {
        if let Err(error) = self.roster.mark_spawn_phase(
            seat.attempt.seat,
            SeatLifecycle::Stopped {
                proof: StopProof { op },
            },
        ) {
            crate::logging::warn(&format!("federation spawn roster stop: {error:#}"));
        }
    }

    fn start_first_turn(&self, seat: &HostSeat, session: &SessionKey, prompt: &str) {
        let handles = self.handles.clone();
        let home = self.home.clone();
        let attempt = seat.attempt;
        let session = session.as_str().to_owned();
        let prompt = prompt.to_owned();
        tokio::spawn(async move {
            loop {
                if crate::turn_activity::session_is_stopped(&session) {
                    return;
                }
                if !super::lease_live(&session) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                if !super::super::budget::session_has_credit(&home, &session) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                let Some(agent) =
                    idle_live_agent(&session, &handles.sessions, &handles.swarm_state.members)
                        .await
                else {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let swarm = LiveTurnSwarmContext::new(
                    &handles.swarm_state.members,
                    &handles.swarm_state.swarms_by_id,
                    &handles.event_history,
                    &handles.event_counter,
                    &handles.swarm_event_tx,
                );
                let input = wake_input(&prompt, None);
                if !spawn_live_turn(&session, agent, input, swarm, None, false).await {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                break;
            }
            let store = super::store::Store::new(&home);
            if let Ok(Some(super::store::SeatBody::Host(mut seat))) =
                store.load_seat(attempt.seat, attempt.generation)
                && seat.initial_prompt.take().is_some()
                && let Err(error) = store.commit(|tx| {
                    store.save_seat(
                        tx,
                        attempt.seat,
                        attempt.generation,
                        &super::store::SeatBody::Host(seat.clone()),
                    )?;
                    Ok(())
                })
            {
                crate::logging::warn(&format!("federation spawn prompt clear: {error:#}"));
            }
        });
    }

    fn resume_wakes(&self, _session: &SessionKey) {
        crate::server::live_turn::deferred_wake::resume_deferred_wakes(&self.handles);
    }

    fn mark_restarted(&self, seat: &HostSeat) {
        let Some(session) = &seat.session else {
            return;
        };
        let session = session.as_str().to_owned();
        let handles = self.handles.clone();
        tokio::spawn(async move {
            let mut members = handles.swarm_state.members.write().await;
            if let Some(member) = members.get_mut(&session) {
                member.status = "waiting".to_string();
            }
        });
    }

    fn runtime_exhausted(&self, seat: &HostSeat) -> bool {
        let Some(session) = &seat.session else {
            return false;
        };
        match jcode_base::worker_budget::runtime_use(session.as_str()) {
            Ok(Some(runtime)) => runtime
                .limit_secs
                .is_some_and(|limit| runtime.used_secs >= limit),
            Ok(None) => false,
            Err(error) => {
                crate::logging::warn(&format!(
                    "federation spawn runtime check for {}: {error:#}",
                    session.as_str()
                ));
                false
            }
        }
    }
}

/// The hosted seat's grant on W: only its resolved route and effort, its
/// resolved tool set, and the runtime cap R sent. A hosted seat cannot spawn.
pub(super) fn hosted_seat_grant(
    seat: &HostSeat,
    route: &str,
    model: &str,
    effort: Option<&str>,
) -> Option<SpawnGrant> {
    let route = route.trim();
    let model = model.trim();
    let model_policy = if route.is_empty() || model.is_empty() {
        SpawnModelPolicy::default()
    } else {
        SpawnModelPolicy {
            route_allowlists: vec![vec![format!("{route}:{model}")]],
            effort_cap: effort.map(str::to_owned),
        }
    };
    let tools = seat.tools.clone();
    let limits = SpawnLimits {
        runtime_secs: seat.runtime_secs,
        ..Default::default()
    };
    if model_policy.is_empty() && tools.is_none() && limits.is_empty() {
        return None;
    }
    Some(SpawnGrant {
        model_policy,
        tools,
        limits,
        ..Default::default()
    })
}
