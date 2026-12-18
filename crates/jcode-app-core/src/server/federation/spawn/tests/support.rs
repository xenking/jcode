//! Test doubles and fixtures for the remote spawn behavior tests.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use futures::future::BoxFuture;
use jcode_federation_types::{
    DaemonId, OpId, Refusal, RefusalKind, Reply, Request, SeatId, SessionKey,
    budget::Envelope,
    offers::{
        OfferTable, PlacementRefusal, ResolvedPlacement, RouteId, RouteOffer, ToolManifestEntry,
    },
    spawn::{
        AttemptId, CommitRequest, Placement, PrepareRequest, SpawnCommand, SpawnOperation,
        StopRequest,
    },
};

use super::super::enroll;
use super::super::hosted::{Hosted, WorkerRuntime};
use super::super::placement::{AdmittedRemote, RemoteAdmission};
use super::super::remote::{Coordinator, SpawnFailure, SpawnSpec, Transport};
use super::super::store::{HostSeat, Store};
use crate::config::AgentsConfig;
use crate::server::harness_listener::federation::offers::{
    GrantConstraints, OwnerPolicy, PlacementInput, PlacementRequest, resolve_placement,
};
use crate::server::harness_listener::federation::roster::Roster;

pub(super) const R: DaemonId = DaemonId::from_bytes([1; 32]);
pub(super) const W: DaemonId = DaemonId::from_bytes([2; 32]);
pub(super) const FAKE_METHOD: &str = "openai-compatible:openai-compatible";

pub(super) struct OpenAdmission {
    pub(super) runtime_secs: Option<u64>,
}

impl OpenAdmission {
    pub(super) fn new() -> Self {
        Self { runtime_secs: None }
    }
}

impl RemoteAdmission for OpenAdmission {
    fn admit<'a>(
        &'a self,
        _placement: &'a ResolvedPlacement,
    ) -> BoxFuture<'a, Result<AdmittedRemote, SpawnFailure>> {
        Box::pin(async move {
            Ok(AdmittedRemote {
                runtime_secs: self.runtime_secs,
                budget: None,
                tools: None,
            })
        })
    }
}

pub(super) struct FakeRuntime {
    pub(super) created: Mutex<Vec<String>>,
    pub(super) seats: Mutex<Vec<HostSeat>>,
    pub(super) stopped: Mutex<Vec<String>>,
    pub(super) starts: Mutex<Vec<String>>,
    pub(super) offers: Arc<Mutex<OfferTable>>,
    pub(super) exhausted: Mutex<HashSet<SeatId>>,
    pub(super) stop_failures: Mutex<u32>,
    pub(super) grandchild: bool,
}

impl Default for FakeRuntime {
    fn default() -> Self {
        Self {
            created: Mutex::new(Vec::new()),
            seats: Mutex::new(Vec::new()),
            stopped: Mutex::new(Vec::new()),
            starts: Mutex::new(Vec::new()),
            offers: Arc::new(Mutex::new(default_offer_table())),
            exhausted: Mutex::new(HashSet::new()),
            stop_failures: Mutex::new(0),
            grandchild: false,
        }
    }
}

impl FakeRuntime {
    pub(super) fn with_offers(table: OfferTable) -> Self {
        let runtime = Self::default();
        *runtime.offers.lock().unwrap() = table;
        runtime
    }

    pub(super) fn with_shared_offers(table: Arc<Mutex<OfferTable>>) -> Self {
        Self {
            offers: table,
            ..Self::default()
        }
    }

    pub(super) fn exhaust(&self, seat: SeatId) {
        self.exhausted.lock().unwrap().insert(seat);
    }

    pub(super) fn fail_next_stops(&self, count: u32) {
        *self.stop_failures.lock().unwrap() = count;
    }
}

impl WorkerRuntime for FakeRuntime {
    fn confirm_placement(&self, placement: &ResolvedPlacement) -> Result<(), PlacementRefusal> {
        let table = self.offers.lock().unwrap().clone();
        crate::server::harness_listener::federation::offers::confirm_placement(&table, placement)
    }

    fn ensure_session(
        &self,
        seat: &HostSeat,
        session: &SessionKey,
        _prompt: &str,
    ) -> anyhow::Result<()> {
        let mut seats = self.seats.lock().unwrap();
        if !seats
            .iter()
            .any(|known| known.session.as_ref() == Some(session))
        {
            seats.push(seat.clone());
        }
        drop(seats);
        let mut created = self.created.lock().unwrap();
        if !created.iter().any(|known| known == session.as_str()) {
            created.push(session.to_string());
        }
        Ok(())
    }

    fn stop_tree(&self, session: &SessionKey, _subtree: bool) -> anyhow::Result<Vec<SessionKey>> {
        {
            let mut failures = self.stop_failures.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                anyhow::bail!("stop tree failed");
            }
        }
        self.stopped.lock().unwrap().push(session.to_string());
        let mut out = vec![session.clone()];
        if self.grandchild {
            out.push("session_grandchild".parse().unwrap());
        }
        Ok(out)
    }

    fn write_execute_binding(&self, _seat: &HostSeat) {}
    fn bind_budget(
        &self,
        _seat: &HostSeat,
        _session: &SessionKey,
        _root: DaemonId,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    fn roster_waiting(&self, _seat: &HostSeat, _restart: bool) -> bool {
        true
    }
    fn roster_stopped(&self, _seat: &HostSeat, _op: OpId) {}
    fn start_first_turn(&self, _seat: &HostSeat, session: &SessionKey, _prompt: &str) {
        self.starts.lock().unwrap().push(session.to_string());
    }
    fn resume_wakes(&self, _session: &SessionKey) {}
    fn mark_restarted(&self, _seat: &HostSeat) {}
    fn runtime_exhausted(&self, seat: &HostSeat) -> bool {
        self.exhausted.lock().unwrap().contains(&seat.attempt.seat)
    }
}

type TableSwap = (Arc<Mutex<OfferTable>>, OfferTable);

pub(super) struct Loopback {
    hosts: Mutex<HashMap<DaemonId, Arc<Hosted>>>,
    tables: Mutex<HashMap<DaemonId, Arc<Mutex<OfferTable>>>>,
    swaps: Mutex<HashMap<DaemonId, TableSwap>>,
    fail: AtomicBool,
}

impl Loopback {
    pub(super) fn new(hosts: HashMap<DaemonId, Arc<Hosted>>) -> Self {
        Self {
            hosts: Mutex::new(hosts),
            tables: Mutex::new(HashMap::new()),
            swaps: Mutex::new(HashMap::new()),
            fail: AtomicBool::new(false),
        }
    }

    pub(super) fn with_table(self, peer: DaemonId, table: Arc<Mutex<OfferTable>>) -> Self {
        self.tables.lock().unwrap().insert(peer, table);
        self
    }

    pub(super) fn swap_on_prepare(
        &self,
        peer: DaemonId,
        table: Arc<Mutex<OfferTable>>,
        next: OfferTable,
    ) {
        self.swaps.lock().unwrap().insert(peer, (table, next));
    }

    pub(super) fn cut(&self) {
        self.fail.store(true, Ordering::SeqCst);
    }

    pub(super) fn restore(&self) {
        self.fail.store(false, Ordering::SeqCst);
    }
}

impl Transport for Loopback {
    fn request(&self, peer: DaemonId, request: Request) -> BoxFuture<'_, anyhow::Result<Reply>> {
        Box::pin(async move {
            if self.fail.load(Ordering::SeqCst) {
                anyhow::bail!("link cut");
            }
            match request {
                Request::Spawn(command) => {
                    if matches!(
                        command.body,
                        jcode_federation_types::spawn::SpawnOperation::Prepare(_)
                    ) && let Some((table, next)) = self.swaps.lock().unwrap().remove(&peer)
                    {
                        *table.lock().unwrap() = next;
                    }
                    let host = self
                        .hosts
                        .lock()
                        .unwrap()
                        .get(&peer)
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("no host {peer}"))?;
                    Ok(Reply::Spawn(host.handle(R, command)))
                }
                Request::DescribeOffers => {
                    let table = self.tables.lock().unwrap().get(&peer).cloned();
                    if let Some(table) = table {
                        return Ok(Reply::Offers(Box::new(table.lock().unwrap().clone())));
                    }
                    let has_host = self.hosts.lock().unwrap().contains_key(&peer);
                    if has_host {
                        Ok(Reply::Offers(Box::new(default_offer_table())))
                    } else {
                        Ok(Reply::Refused(Refusal::new(
                            RefusalKind::Unavailable,
                            "no offers in loopback",
                        )))
                    }
                }
                Request::SpawnLease(_) => Ok(Reply::Refused(Refusal::new(
                    RefusalKind::Unsupported,
                    "no lease in loopback",
                ))),
                _ => Ok(Reply::Refused(Refusal::new(
                    RefusalKind::Unsupported,
                    "unsupported",
                ))),
            }
        })
    }
}

pub(super) fn offer_table(routes: &[(&str, &[&str], Option<&str>)], tools: &[&str]) -> OfferTable {
    let offers = routes
        .iter()
        .enumerate()
        .map(|(index, (model, efforts, cap))| {
            let efforts: Vec<String> = efforts.iter().map(|level| (*level).to_owned()).collect();
            let offer = RouteOffer::new(
                RouteId::from_bytes([(index + 1) as u8; 16]),
                FAKE_METHOD,
                model,
                efforts,
                None,
            )
            .unwrap();
            offer.with_effort_cap(cap.map(str::to_owned)).unwrap()
        })
        .collect();
    let entries = tools
        .iter()
        .map(|name| {
            ToolManifestEntry::new(name, &serde_json::json!({"type": "object"}), false).unwrap()
        })
        .collect();
    OfferTable::build(offers, entries).unwrap()
}

pub(super) fn default_offer_table() -> OfferTable {
    offer_table(
        &[("fake-model", &["low", "high"], None)],
        &["read", "write", "bash"],
    )
}

pub(super) fn placement_for(table: &OfferTable, model: &str) -> ResolvedPlacement {
    resolve_placement(PlacementInput {
        agents: &AgentsConfig::default(),
        owner: &OwnerPolicy::default(),
        grant: &GrantConstraints::open(),
        offers: table,
        request: &PlacementRequest {
            model: Some(model.to_owned()),
            effort: Some("low".to_owned()),
            ..PlacementRequest::default()
        },
    })
    .unwrap()
}

pub(super) fn default_placement() -> ResolvedPlacement {
    placement_for(&default_offer_table(), "openai-compatible:fake-model")
}

pub(super) fn key(text: &str) -> SessionKey {
    text.parse().unwrap()
}

pub(super) fn peer_env() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let home_r = temp.path().join("r");
    let home_w = temp.path().join("w");
    std::fs::create_dir_all(home_r.join("federation")).unwrap();
    std::fs::create_dir_all(home_w.join("federation")).unwrap();
    (temp, home_r, home_w)
}

pub(super) fn hosted(home_w: &std::path::Path, runtime: Arc<FakeRuntime>) -> Arc<Hosted> {
    let store = Store::new(home_w);
    store.initialize().unwrap();
    enroll::enroll(home_w, R, &[]).unwrap();
    Arc::new(Hosted::new(home_w.to_path_buf(), runtime))
}

pub(super) fn prepare_cmd_with(
    op: u8,
    seat: SeatId,
    generation: u64,
    placement: ResolvedPlacement,
    runtime_secs: Option<u64>,
) -> SpawnCommand {
    SpawnCommand {
        op: OpId::from_bytes([op; 16]),
        body: SpawnOperation::Prepare(PrepareRequest {
            attempt: AttemptId::new(seat, generation),
            coordinator: key("session_root"),
            placement: Box::new(placement),
            workspace: None,
            budget: Envelope {
                requests: 5,
                ..Envelope::ZERO
            },
            label: Some("fox".into()),
            runtime_secs,
        }),
    }
}

pub(super) fn prepare_cmd(op: u8, seat: SeatId, generation: u64) -> SpawnCommand {
    prepare_cmd_with(op, seat, generation, default_placement(), None)
}

pub(super) fn commit_cmd(op: u8, seat: SeatId, generation: u64) -> SpawnCommand {
    SpawnCommand {
        op: OpId::from_bytes([op; 16]),
        body: SpawnOperation::Commit(CommitRequest {
            attempt: AttemptId::new(seat, generation),
            prompt: "do the task".into(),
            label: Some("fox".into()),
            address: "fox@w".into(),
            coordinator_address: "coordinator@11111111".into(),
        }),
    }
}

pub(super) fn stop_cmd(op: u8, seat: SeatId, generation: u64) -> SpawnCommand {
    SpawnCommand {
        op: OpId::from_bytes([op; 16]),
        body: SpawnOperation::Stop(StopRequest {
            attempt: AttemptId::new(seat, generation),
            subtree: true,
        }),
    }
}

pub(super) fn coordinator(
    home_r: &std::path::Path,
    hosts: HashMap<DaemonId, Arc<Hosted>>,
) -> (Coordinator, Arc<Loopback>) {
    Store::new(home_r).initialize().unwrap();
    let roster = Roster::new(home_r.to_path_buf());
    let transport = Arc::new(Loopback::new(hosts));
    (
        Coordinator::new(home_r.to_path_buf(), roster, transport.clone()),
        transport,
    )
}

pub(super) fn spec_with(
    coordinator: &str,
    label: &str,
    peer: DaemonId,
    budget: Envelope,
    request: PlacementRequest,
    grant_constraints: GrantConstraints,
    runtime_secs: Option<u64>,
) -> SpawnSpec {
    SpawnSpec {
        coordinator: key(coordinator),
        placement: Placement {
            peer,
            workspace: None,
        },
        host_label: "w".into(),
        label: label.into(),
        prompt: "do the task".into(),
        request,
        grant_constraints,
        agents: AgentsConfig::default(),
        owner: OwnerPolicy::default(),
        budget,
        isolation: None,
        admission: Arc::new(OpenAdmission { runtime_secs }),
    }
}

pub(super) fn spec(coordinator: &str, label: &str, peer: DaemonId, budget: Envelope) -> SpawnSpec {
    spec_with(
        coordinator,
        label,
        peer,
        budget,
        PlacementRequest::default(),
        GrantConstraints::open(),
        None,
    )
}
