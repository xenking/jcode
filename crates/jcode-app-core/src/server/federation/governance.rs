//! The only dispatcher for the local and iroh governance listeners.

mod enrollment;
mod projection;
mod remote;
#[cfg(test)]
mod remote_tests;
mod store;
mod submit;
#[cfg(test)]
mod tests;
mod transcript;
#[cfg(test)]
mod transcript_crash_tests;
#[cfg(test)]
mod transcript_emission_tests;
#[cfg(test)]
mod transcript_failover_tests;
#[cfg(test)]
mod transcript_response_tests;
#[cfg(test)]
mod transcript_tests;
mod transport;

pub use enrollment::{Credential, enroll};
pub use transport::local_socket_path;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
#[cfg(test)]
use jcode_federation_types::governance::Command;
use jcode_federation_types::{
    Cursor, FrameError, OpId, decode_frame,
    governance::{
        HEARTBEAT, Position, Refusal, ReplayItem, Reply, Request, Seat, SeatId, Snapshot,
        SubmitOutcome, SwarmId,
    },
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{Mutex, broadcast::error::RecvError},
    time::Instant,
};

use super::{inbox::Inbox, next_boot, settle_forever, wake::SessionWakes};
use crate::server::{SessionAgents, live_turn::LiveTurnSwarmContext};
use enrollment::{Enrollment, Principal};
use projection::{BindingFloors, Epoch};
use remote::RemoteSeats;
use store::Store;
use transcript::{DELIVERY_BATCH, Transcript};
pub(crate) use transcript::{
    TurnOutcome, context_stored, inserted_message_stored, member_joined, member_left,
    message_stored, observes, turn_finished,
};

#[cfg(test)]
pub(crate) fn observe_for_test(session: &str) {
    transcript::observe_test_seat(session);
}

#[cfg(test)]
pub(crate) fn reset_observation_for_test() {
    transcript::reset_for_test();
}

pub struct Governance {
    store: Store,
    writes: Mutex<()>,
    swarm: LiveTurnSwarmContext,
    inbox: Arc<Inbox<SessionWakes>>,
    epoch: Epoch,
    binding_floors: BindingFloors,
    transcript: Arc<Transcript>,
    remote: Arc<RemoteSeats>,
}

const REMOTE_POLL: Duration = Duration::from_millis(100);

impl Governance {
    pub(in crate::server) fn configured(home: &Path) -> Result<bool> {
        Ok(enrollment::path(&home.join("governance")).try_exists()?)
    }

    pub(in crate::server) fn open(
        home: &Path,
        sessions: SessionAgents,
        swarm: LiveTurnSwarmContext,
    ) -> Result<Arc<Self>> {
        let dir = home.join("governance");
        std::fs::create_dir_all(&dir)?;
        let lease = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("listener.lock"))?;
        lease
            .try_lock()
            .context("another daemon owns this governance store")?;
        let epoch = Epoch::new(next_boot(&dir.join("boot"))?)?;
        let binding_floors = match Enrollment::load(&dir) {
            Ok(policy) => BindingFloors::new(policy.native_targets()),
            Err(error) => {
                crate::logging::warn(&format!(
                    "Governance enrollment unavailable at startup: {error:#}"
                ));
                BindingFloors::new(std::iter::empty())
            }
        };
        let inbox = Arc::new(Inbox::open(
            dir.join("inbox"),
            dir.join("no-daemon-links"),
            SessionWakes::new(sessions, swarm.clone()).with_governance_lease(lease),
        )?);
        let transcript = Arc::new(Transcript::open(&dir)?);
        let store = Store::open(dir)?;
        let remote = Arc::new(RemoteSeats::new());
        let governance = Arc::new(Self {
            store,
            writes: Mutex::new(()),
            swarm,
            inbox,
            epoch,
            binding_floors,
            transcript,
            remote,
        });
        governance.start_remote_watch();
        Ok(governance)
    }

    fn start_remote_watch(self: &Arc<Self>) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let weak = Arc::downgrade(self);
        handle.spawn(async move {
            let mut tick = tokio::time::interval(REMOTE_POLL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let Some(governance) = weak.upgrade() else {
                    return;
                };
                governance.refresh_remote();
            }
        });
    }

    fn refresh_remote(&self) {
        let rows = crate::server::harness_listener::federation::roster::observe_rows_snapshot();
        self.remote
            .refresh(&rows, self.epoch, &self.swarm.event_counter);
    }

    async fn sessions_for(&self, native: &str) -> HashSet<String> {
        match self.swarm.swarms_by_id.read().await.get(native) {
            Some(sessions) => sessions.clone(),
            None => HashSet::new(),
        }
    }

    pub(in crate::server) async fn settle(self: Arc<Self>) {
        settle_forever(self.inbox.clone()).await;
    }

    /// iroh calls this before accepting a governance frame, after checking
    /// the endpoint's role in the transport allowlist.
    pub fn admits(&self, credential: Credential) -> bool {
        match self.authority(credential) {
            Ok(authority) => authority.is_some(),
            Err(error) => {
                crate::logging::warn(&format!("governance enrollment refused: {error:#}"));
                false
            }
        }
    }

    #[cfg(unix)]
    pub(in crate::server) async fn listen_local(
        self: Arc<Self>,
        daemon_socket: std::path::PathBuf,
    ) -> Result<()> {
        transport::listen_local(daemon_socket, move |stream| {
            let governance = self.clone();
            async move {
                let (mut recv, send) = stream.into_split();
                let credential = Credential::Local(transport::read(&mut recv).await?);
                anyhow::ensure!(
                    governance.admits(credential),
                    "local governance credential not enrolled"
                );
                governance.serve(credential, recv, send).await
            }
        })
        .await
    }

    pub async fn serve(
        &self,
        credential: Credential,
        mut recv: impl AsyncRead + Unpin,
        mut send: impl AsyncWrite + Unpin,
    ) -> Result<()> {
        let request = loop {
            let body = match transport::read_body(&mut recv).await {
                Ok(Some(body)) => body,
                Ok(None) => return Ok(()),
                Err(error) if error.is::<FrameError>() => {
                    return transport::write(&mut send, &refused(Refusal::InvalidRequest)).await;
                }
                Err(error) => return Err(error),
            };
            if let Ok(request) = decode_frame::<Request>(&body) {
                break request;
            }
            let Some(reply) = unsupported_request(&body) else {
                return transport::write(&mut send, &refused(Refusal::InvalidRequest)).await;
            };
            transport::write(&mut send, &reply).await?;
        };
        let Request::Subscribe {
            swarm,
            mut after,
            transcript: resume,
        } = request
        else {
            let op = match &request {
                Request::Submit { op, .. } => Some(*op),
                _ => None,
            };
            let reply = self
                .dispatch(credential, request)
                .await
                .unwrap_or_else(|error| {
                    crate::logging::warn(&format!("governance request failed: {error:#}"));
                    match op {
                        Some(op) => Reply::Submitted {
                            outcome: SubmitOutcome::Unknown { op },
                        },
                        None => refused(Refusal::Unavailable),
                    }
                });
            return transport::write(&mut send, &reply).await;
        };
        let mut transcript_positions: HashMap<SeatId, Position> = resume
            .into_iter()
            .map(|entry| (entry.seat, entry.after))
            .collect();

        let mut events = self.swarm.event_tx.subscribe();
        let mut transcript_wake = self.transcript.subscribe();
        let mut remote_wake = self.remote.subscribe();
        let mut unavailable = HashSet::new();
        let mut heartbeat = Instant::now();
        loop {
            let Some(tick) = self.subscribe_replay(credential, swarm, after).await? else {
                return transport::write(&mut send, &refused(Refusal::NotVisible)).await;
            };
            after = tick.cursor;
            let transcript_native = tick.transcript_native;
            let permitted = transcript_native.is_some();
            for item in tick.items {
                transport::write(&mut send, &Reply::Replay { item }).await?;
            }
            if permitted {
                for seat in tick.remote_seats {
                    if unavailable.insert(seat) {
                        transport::write(
                            &mut send,
                            &Reply::Replay {
                                item: ReplayItem::TranscriptUnavailable { seat },
                            },
                        )
                        .await?;
                    }
                }
            }
            let mut batch_full = false;
            if let Some(native) = transcript_native {
                self.observe_transcript_seats(swarm, &native).await;
                let items =
                    self.transcript
                        .deliver(swarm, &mut transcript_positions, DELIVERY_BATCH);
                batch_full = items.len() >= DELIVERY_BATCH;
                for item in items {
                    transport::write(&mut send, &Reply::Replay { item }).await?;
                }
            }
            if batch_full {
                continue;
            }
            if Instant::now() >= heartbeat {
                transport::write(
                    &mut send,
                    &Reply::Replay {
                        item: ReplayItem::Heartbeat,
                    },
                )
                .await?;
                heartbeat = Instant::now() + HEARTBEAT;
            }
            tokio::select! {
                result = events.recv() => {
                    if matches!(result, Err(RecvError::Closed)) {
                        return Ok(());
                    }
                }
                result = transcript_wake.recv(), if permitted => {
                    if matches!(result, Err(RecvError::Closed)) {
                        return Ok(());
                    }
                }
                result = remote_wake.recv() => {
                    if matches!(result, Err(RecvError::Closed)) {
                        return Ok(());
                    }
                }
                () = tokio::time::sleep_until(heartbeat) => {}
            }
        }
    }

    fn authority(&self, credential: Credential) -> Result<Option<(Enrollment, Principal)>> {
        let policy = Enrollment::load(self.store.dir())?;
        Ok(policy
            .authenticate(credential)?
            .map(|principal| (policy, principal)))
    }

    fn scope<'a>(
        &self,
        policy: &'a Enrollment,
        principal: &Principal,
        swarm: SwarmId,
    ) -> Result<Option<Option<&'a str>>> {
        Ok(self
            .store
            .mission(swarm)?
            .filter(|mission| principal.allows(mission))
            .map(|mission| policy.target(&mission)))
    }

    async fn dispatch(&self, credential: Credential, request: Request) -> Result<Reply> {
        // Mutation requests read enrollment under the mutation gate so an
        // authorization decision cannot be obsolete by the time they act.
        // EnsureSwarm holds it here; Submit acquires and reloads it inside
        // `submit` so a remote network wait does not hold this gate.
        let _write = match &request {
            Request::EnsureSwarm { .. } => Some(self.writes.lock().await),
            _ => None,
        };
        let request = match request {
            Request::Submit { op, seat, command } => {
                let outcome = match self.submit(credential, op, seat, command).await {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        crate::logging::warn(&format!(
                            "governance submit is unresolved: {error:#}"
                        ));
                        SubmitOutcome::Unknown { op }
                    }
                };
                return Ok(Reply::Submitted { outcome });
            }
            other => other,
        };
        let Some((policy, principal)) = self.authority(credential)? else {
            return Ok(refused_for(&request, Refusal::NotVisible));
        };
        let reply = match request {
            Request::EnsureSwarm { op, mission, .. } => {
                if !principal.allows(&mission) {
                    return Ok(refused(Refusal::NotVisible));
                }
                match self.store.ensure(&principal.service, op, &mission)? {
                    Ok(swarm) => Reply::Ensured { swarm },
                    Err(reason) => refused(reason),
                }
            }
            Request::Inspect { swarm } => {
                let Some(native) = self.scope(&policy, &principal, swarm)? else {
                    return Ok(refused(Refusal::NotVisible));
                };
                Reply::Snapshot(self.inspect(swarm, native).await)
            }
            // Handled under its own mutation gate above.
            Request::Submit { op, .. } => Reply::Submitted {
                outcome: refused_submit(Some(op), Refusal::NotVisible),
            },
            Request::GetObject { swarm, .. } => {
                if self.scope(&policy, &principal, swarm)?.is_some() {
                    refused(Refusal::ObjectTransferUnavailable)
                } else {
                    refused(Refusal::NotVisible)
                }
            }
            Request::Subscribe { .. } => refused(Refusal::InvalidCommand),
        };
        Ok(reply)
    }

    async fn inspect(&self, swarm: SwarmId, native: Option<&str>) -> Snapshot {
        self.refresh_remote();
        let sessions = match native {
            Some(native) => self.sessions_for(native).await,
            None => HashSet::new(),
        };
        self.remote
            .sync_visibility(swarm, &sessions, self.epoch, &self.swarm.event_counter);
        let (cursor, remote_now) = if native.is_some() {
            // Hold the native history read across the remote snapshot so a
            // concurrent roster change cannot be allocated behind the cursor
            // this snapshot returns.
            let history = self.swarm.event_history.read().await;
            let remote = self.remote.window(swarm);
            let latest = self.epoch.latest(&history).max(
                remote
                    .entries
                    .last()
                    .map_or_else(|| self.epoch.base(), |entry| entry.cursor),
            );
            let binding_floor = self.binding_floors.floor(native, latest);
            let floor = remote
                .floor
                .map_or_else(|| self.epoch.base(), |floor| floor.max(binding_floor));
            let cursor = latest.max(binding_floor).max(floor);
            let remote_now = self.remote.snapshot(&sessions);
            (cursor, remote_now)
        } else {
            (self.epoch.base(), self.remote.snapshot(&sessions))
        };
        let mut seats: BTreeMap<SeatId, Seat> = BTreeMap::new();
        if let Some(native) = native {
            let members = self.swarm.members.read().await;
            let roster = self.swarm.swarms_by_id.read().await;
            for member in roster
                .get(native)
                .into_iter()
                .flatten()
                .filter_map(|id| members.get(id))
                .filter(|member| member.swarm_id.as_deref() == Some(native))
            {
                let seat = projection::seat(swarm, member);
                seats.insert(seat.id, seat);
            }
        }
        for seat in remote_now {
            seats.entry(seat.id).or_insert(seat);
        }
        Snapshot {
            swarm,
            seats: seats.into_values().collect(),
            cursor,
        }
    }

    async fn subscribe_replay(
        &self,
        credential: Credential,
        swarm: SwarmId,
        after: Cursor,
    ) -> Result<Option<SubscribeTick>> {
        let Some((policy, principal)) = self.authority(credential)? else {
            return Ok(None);
        };
        let Some(mission) = self
            .store
            .mission(swarm)?
            .filter(|mission| principal.allows(mission))
        else {
            return Ok(None);
        };
        let native = policy.target(&mission);
        self.refresh_remote();
        let sessions = match native {
            Some(native) => self.sessions_for(native).await,
            None => HashSet::new(),
        };
        self.remote
            .sync_visibility(swarm, &sessions, self.epoch, &self.swarm.event_counter);
        // Hold the native history read while capturing the remote window. A
        // native event id allocated after this point cannot overtake a remote
        // entry appended after the window, so the cursor never skips it.
        let history = self.swarm.event_history.read().await;
        let remote = self.remote.window(swarm);
        let remote_seats: Vec<SeatId> = self
            .remote
            .snapshot(&sessions)
            .into_iter()
            .map(|seat| seat.id)
            .collect();
        let latest = self.epoch.latest(&history).max(
            remote
                .entries
                .last()
                .map_or_else(|| self.epoch.base(), |entry| entry.cursor),
        );
        let floor = self.binding_floors.floor(native, latest);
        let (cursor, items) = self.epoch.replay(
            &history,
            &remote.entries,
            remote.floor,
            swarm,
            native,
            after,
            floor,
        );
        let transcript_native = if principal.transcript_allows(&mission) {
            native.map(str::to_owned)
        } else {
            None
        };
        Ok(Some(SubscribeTick {
            cursor,
            items,
            transcript_native,
            remote_seats,
        }))
    }

    /// Snapshot the bound seats and apply them while the membership read lock
    /// is held, so a concurrent departure cannot be overwritten by a stale
    /// snapshot.
    async fn observe_transcript_seats(&self, swarm: SwarmId, native: &str) {
        let members = self.swarm.members.read().await;
        let seats: Vec<(SeatId, String)> = members
            .values()
            .filter(|member| member.swarm_id.as_deref() == Some(native))
            .map(|member| {
                (
                    projection::seat_id(swarm, &member.session_id),
                    member.session_id.clone(),
                )
            })
            .collect();
        transcript::observe_seats(&self.transcript, swarm, native, &seats);
    }
}

struct SubscribeTick {
    cursor: Cursor,
    items: Vec<ReplayItem>,
    /// The bound native swarm when this principal may read transcripts.
    transcript_native: Option<String>,
    /// Seats of this swarm that run on another daemon and have no transcript
    /// journal on this daemon.
    remote_seats: Vec<SeatId>,
}

fn refused(reason: Refusal) -> Reply {
    Reply::Refused { reason }
}

fn refused_for(request: &Request, reason: Refusal) -> Reply {
    if let Request::Submit { op, .. } = request {
        Reply::Submitted {
            outcome: refused_submit(Some(*op), reason),
        }
    } else {
        refused(reason)
    }
}

fn refused_submit(op: Option<OpId>, reason: Refusal) -> SubmitOutcome {
    SubmitOutcome::Refused { reason, op }
}

fn unsupported_request(body: &[u8]) -> Option<Reply> {
    let envelope: serde_json::Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(error) => {
            crate::logging::debug(&format!(
                "Invalid governance JSON at {}:{}",
                error.line(),
                error.column()
            ));
            return None;
        }
    };
    match envelope.get("type")?.as_str()? {
        "submit" => Some(Reply::Submitted {
            outcome: refused_submit(
                envelope
                    .get("op")
                    .and_then(|op| op.as_str())
                    .and_then(read_refused_op),
                Refusal::Unsupported,
            ),
        }),
        _ => Some(refused(Refusal::Unsupported)),
    }
}

fn read_refused_op(value: &str) -> Option<OpId> {
    match value.parse() {
        Ok(op) => Some(op),
        Err(error) => {
            crate::logging::debug(&format!("Cannot echo governance operation ID: {error}"));
            None
        }
    }
}
