use std::{
    path::Path,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use jcode_federation_types::{
    OpId,
    governance::{
        Command, Position, ReplayItem, Reply, SeatId, SeatSelector, SubmitOutcome, TurnStop,
    },
};
use tokio::{
    io::DuplexStream,
    sync::{Mutex, Notify, RwLock, broadcast, mpsc},
};

use super::tests::CLIENT;
use super::*;
use crate::{
    agent::Agent,
    message::{ContentBlock, Message, Role, StreamEvent, ToolDefinition},
    protocol::ServerEvent,
    provider::{EventStream, Provider},
    server::{SwarmMember, session_manager::SessionManager},
    tool::Registry,
};

struct HomeGuard(Option<std::ffi::OsString>);

impl HomeGuard {
    fn set(path: &Path) -> Self {
        let previous = jcode_env::var_os("JCODE_HOME");
        crate::env::set_var("JCODE_HOME", path);
        Self(previous)
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        match self.0.take() {
            Some(value) => crate::env::set_var("JCODE_HOME", value),
            None => crate::env::remove_var("JCODE_HOME"),
        }
    }
}

#[derive(Clone)]
pub(super) enum Step {
    Events(Vec<StreamEvent>),
    Error(String),
    Block {
        started: Arc<AtomicBool>,
        release: Option<Arc<Notify>>,
        events: Vec<StreamEvent>,
    },
}

#[derive(Clone)]
pub(super) struct Scripted {
    calls: Arc<AtomicU64>,
    steps: Arc<StdMutex<Vec<Step>>>,
    model: Arc<StdMutex<String>>,
}

impl Scripted {
    pub(super) fn new(steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            calls: Arc::new(AtomicU64::new(0)),
            steps: Arc::new(StdMutex::new(steps)),
            model: Arc::new(StdMutex::new("fake-model".to_owned())),
        })
    }

    fn set_model(&self, model: &str) {
        *self.model.lock().unwrap() = model.to_owned();
    }
}

pub(super) fn text_turn(text: &str, input: u64, output: u64) -> Step {
    Step::Events(vec![
        StreamEvent::TextDelta(text.to_owned()),
        StreamEvent::TokenUsage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
        },
        StreamEvent::MessageEnd {
            stop_reason: Some("end_turn".into()),
        },
    ])
}

#[async_trait::async_trait]
impl Provider for Scripted {
    fn name(&self) -> &str {
        "governance-emission-test"
    }

    fn model(&self) -> String {
        self.model.lock().unwrap().clone()
    }

    fn set_model(&self, model: &str) -> Result<()> {
        *self.model.lock().unwrap() = model.to_owned();
        Ok(())
    }

    fn fork(&self) -> Arc<dyn Provider> {
        Arc::new(self.clone())
    }

    async fn complete(
        &self,
        _: &[Message],
        _: &[ToolDefinition],
        _: &str,
        _: Option<&str>,
    ) -> Result<EventStream> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) as usize;
        let step = self
            .steps
            .lock()
            .unwrap()
            .get(call)
            .cloned()
            .unwrap_or_else(|| text_turn("done", 1, 1));
        match step {
            Step::Events(events) => Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok)))),
            Step::Error(message) => Err(anyhow::anyhow!(message)),
            Step::Block {
                started,
                release,
                events,
            } => {
                started.store(true, Ordering::SeqCst);
                match release {
                    Some(release) => release.notified().await,
                    None => std::future::pending::<()>().await,
                }
                Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
            }
        }
    }
}

pub(super) struct Harness {
    pub(super) home: tempfile::TempDir,
    _home: HomeGuard,
    pub(super) agent: Arc<Mutex<Agent>>,
    pub(super) sessions: Arc<SessionManager>,
    pub(super) gov: Arc<Governance>,
    pub(super) swarm: SwarmId,
    pub(super) seat: SeatId,
    pub(super) session: String,
    pub(super) events: mpsc::UnboundedReceiver<ServerEvent>,
}

pub(super) async fn harness(provider: Arc<Scripted>) -> Harness {
    super::transcript::reset_for_test();
    let home = tempfile::tempdir().unwrap();
    let _home = HomeGuard::set(home.path());
    let mut agent = Agent::new(provider, Registry::empty());
    agent.set_memory_enabled(false);
    let session = agent.session_id().to_owned();
    let agent = Arc::new(Mutex::new(agent));
    let sessions = Arc::new(SessionManager::from_agents(
        [(session.clone(), agent.clone())].into(),
    ));
    let gov = tests::setup(home.path(), sessions.clone());
    let events = insert_member(&gov, &session).await;
    let swarm = tests::ensured(&gov).await;
    let Reply::Snapshot(snapshot) = tests::request(&gov, CLIENT, Request::Inspect { swarm }).await
    else {
        panic!("expected a snapshot");
    };
    let seat = snapshot.seats[0].id;
    enroll(
        home.path(),
        CLIENT,
        "controller".parse().unwrap(),
        ["mission".parse().unwrap()].into(),
        ["mission".parse().unwrap()].into(),
        [("mission".parse().unwrap(), "native".to_owned())].into(),
    )
    .unwrap();
    Harness {
        home,
        _home,
        agent,
        sessions,
        gov,
        swarm,
        seat,
        session,
        events,
    }
}

pub(super) fn context() -> LiveTurnSwarmContext {
    LiveTurnSwarmContext::new(
        &Arc::new(RwLock::default()),
        &Arc::new(RwLock::default()),
        &Arc::new(RwLock::default()),
        &Arc::new(AtomicU64::new(1)),
        &broadcast::channel(16).0,
    )
}

pub(super) async fn insert_member(
    gov: &Governance,
    session: &str,
) -> mpsc::UnboundedReceiver<ServerEvent> {
    use jcode_swarm_core::{SwarmLifecycleStatus, SwarmMemberRecord, SwarmRole};

    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let member = SwarmMember::from_record(
        SwarmMemberRecord {
            session_id: session.to_owned(),
            working_dir: None,
            swarm_id: Some("native".into()),
            swarm_enabled: true,
            status: SwarmLifecycleStatus::Ready,
            detail: None,
            task_label: None,
            friendly_name: Some("worker".into()),
            report_back_to_session_id: None,
            latest_completion_report: None,
            role: SwarmRole::from("agent".to_owned()),
            is_headless: true,
        },
        event_tx,
    );
    gov.swarm
        .members
        .write()
        .await
        .insert(session.to_owned(), member);
    gov.swarm
        .swarms_by_id
        .write()
        .await
        .insert("native".into(), [session.to_owned()].into());
    event_rx
}

async fn await_observed(session: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !super::transcript::session_observed(session) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("seat was not observed");
}

async fn await_flag(flag: &AtomicBool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !flag.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("provider did not reach the blocking call");
}

pub(super) async fn await_done(rx: &mut mpsc::UnboundedReceiver<ServerEvent>) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(event) = rx.recv().await {
            let event = match event {
                ServerEvent::TurnEvent { event, .. } => *event,
                other => other,
            };
            match event {
                ServerEvent::Done { .. } => return,
                ServerEvent::Error { message, .. } => panic!("fake turn failed: {message}"),
                _ => {}
            }
        }
        panic!("seat event channel closed");
    })
    .await
    .expect("provider turn did not complete");
}

pub(super) async fn subscribe(
    gov: &Arc<Governance>,
    session: &str,
    swarm: SwarmId,
) -> (DuplexStream, tokio::task::JoinHandle<Result<()>>) {
    let Reply::Snapshot(snapshot) = tests::request(gov, CLIENT, Request::Inspect { swarm }).await
    else {
        panic!("expected a snapshot");
    };
    let request = Request::Subscribe {
        swarm,
        after: snapshot.cursor,
        transcript: Vec::new(),
    };
    let (reader, task) = tests::stream(gov, CLIENT, &request).await;
    await_observed(session).await;
    (reader, task)
}

pub(super) async fn submit_send(gov: &Arc<Governance>, seat: SeatSelector, op: OpId, text: &str) {
    assert!(matches!(
        tests::request(
            gov,
            CLIENT,
            Request::Submit {
                op,
                seat,
                command: Command::Send {
                    text: text.to_owned(),
                },
            },
        )
        .await,
        Reply::Submitted {
            outcome: SubmitOutcome::Receipt(_)
        }
    ));
}

fn transcript_kind(item: &ReplayItem) -> Option<&'static str> {
    match item {
        ReplayItem::TranscriptPrompt { .. } => Some("prompt"),
        ReplayItem::TranscriptMessage { .. } => Some("message"),
        ReplayItem::TranscriptToolCall { .. } => Some("tool_call"),
        ReplayItem::TranscriptTurnEnd { .. } => Some("turn_end"),
        ReplayItem::TranscriptTurnError { .. } => Some("turn_error"),
        ReplayItem::TranscriptUsage { .. } => Some("usage"),
        ReplayItem::TranscriptGap { .. } => Some("gap"),
        _ => None,
    }
}

pub(super) async fn next_transcript(client: &mut DuplexStream) -> ReplayItem {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match tests::reply(client).await {
                Reply::Replay { item } if transcript_kind(&item).is_some() => return item,
                _ => {}
            }
        }
    })
    .await
    .expect("transcript item deadline")
}

async fn optional_transcript(client: &mut DuplexStream, window: Duration) -> Option<ReplayItem> {
    let deadline = tokio::time::Instant::now() + window;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, tests::reply(client)).await {
            Ok(Reply::Replay { item }) if transcript_kind(&item).is_some() => return Some(item),
            Ok(_) => {}
            Err(_) => return None,
        }
    }
}

pub(super) async fn collect_turn(client: &mut DuplexStream) -> Vec<ReplayItem> {
    let mut items = Vec::new();
    loop {
        let item = next_transcript(client).await;
        let ended = matches!(item, ReplayItem::TranscriptTurnEnd { .. });
        items.push(item);
        if ended {
            break;
        }
    }
    if let Some(item) = optional_transcript(client, Duration::from_millis(500)).await {
        items.push(item);
    }
    items
}

fn last_position(items: &[ReplayItem]) -> Position {
    let mut last = Position(0);
    for item in items {
        if let ReplayItem::TranscriptPrompt { position, .. }
        | ReplayItem::TranscriptMessage { position, .. }
        | ReplayItem::TranscriptToolCall { position, .. }
        | ReplayItem::TranscriptTurnEnd { position, .. }
        | ReplayItem::TranscriptTurnError { position, .. }
        | ReplayItem::TranscriptUsage { position, .. } = item
        {
            last = last.max(*position);
        }
    }
    last
}

pub(super) fn prompt_texts(items: &[ReplayItem]) -> Vec<&str> {
    items
        .iter()
        .filter_map(|item| match item {
            ReplayItem::TranscriptPrompt { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn activation_mid_turn_emits_tail_without_usage() {
    let _lock = crate::storage::lock_test_env();
    let started = Arc::new(AtomicBool::new(false));
    let release = Arc::new(Notify::new());
    let provider = Scripted::new(vec![
        Step::Events(vec![
            StreamEvent::TextDelta("first".into()),
            StreamEvent::ToolUseStart {
                id: "call-1".into(),
                name: "missing_probe".into(),
            },
            StreamEvent::ToolInputDelta("{}".into()),
            StreamEvent::ToolUseEnd,
            StreamEvent::TokenUsage {
                input_tokens: Some(10),
                output_tokens: Some(2),
                cache_read_input_tokens: Some(1),
                cache_creation_input_tokens: None,
            },
            StreamEvent::MessageEnd {
                stop_reason: Some("tool_use".into()),
            },
        ]),
        Step::Block {
            started: started.clone(),
            release: Some(release.clone()),
            events: vec![
                StreamEvent::TextDelta("second".into()),
                StreamEvent::TokenUsage {
                    input_tokens: Some(20),
                    output_tokens: Some(3),
                    cache_read_input_tokens: None,
                    cache_creation_input_tokens: Some(0),
                },
                StreamEvent::MessageEnd {
                    stop_reason: Some("end_turn".into()),
                },
            ],
        },
    ]);
    let mut h = harness(provider).await;
    let selector = SeatSelector {
        swarm: h.swarm,
        seat: h.seat,
    };
    submit_send(&h.gov, selector, OpId::from_bytes([21; 16]), "probe").await;
    await_flag(&started).await;
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    release.notify_one();
    await_done(&mut h.events).await;
    let items = collect_turn(&mut reader).await;
    task.abort();
    assert!(items.iter().all(|item| !matches!(
        item,
        ReplayItem::TranscriptPrompt { .. }
            | ReplayItem::TranscriptToolCall { .. }
            | ReplayItem::TranscriptUsage { .. }
    )));
    assert!(items.iter().any(
        |item| matches!(item, ReplayItem::TranscriptMessage { text, .. } if text == "second")
    ));
    assert!(items.iter().any(|item| matches!(
        item,
        ReplayItem::TranscriptTurnEnd {
            stop_reason: TurnStop::Completed,
            ..
        }
    )));
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn seat_leave_and_rejoin_emit_new_facts_only() {
    let _lock = crate::storage::lock_test_env();
    let provider = Scripted::new(vec![
        text_turn("first reply", 1, 1),
        text_turn("private reply", 1, 1),
        text_turn("rejoined reply", 1, 1),
    ]);
    let mut h = harness(provider).await;
    let selector = SeatSelector {
        swarm: h.swarm,
        seat: h.seat,
    };
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    submit_send(&h.gov, selector, OpId::from_bytes([22; 16]), "first").await;
    await_done(&mut h.events).await;
    let first = collect_turn(&mut reader).await;
    assert!(
        prompt_texts(&first)
            .iter()
            .any(|text| text.contains("first"))
    );
    let last_first = last_position(&first);
    h.gov.swarm.members.write().await.remove(&h.session);
    h.gov.swarm.swarms_by_id.write().await.remove("native");
    crate::server::harness_listener::federation::governance::member_left("native", &h.session);
    {
        let mut agent = h.agent.lock().await;
        agent.run_once("private after leave").await.unwrap();
    }
    let quiet = optional_transcript(&mut reader, Duration::from_millis(400)).await;
    assert!(quiet.is_none(), "left seat emitted {quiet:?}");
    h.events = insert_member(&h.gov, &h.session).await;
    crate::server::harness_listener::federation::governance::member_joined("native", &h.session);
    submit_send(&h.gov, selector, OpId::from_bytes([23; 16]), "rejoined").await;
    await_done(&mut h.events).await;
    let third = collect_turn(&mut reader).await;
    task.abort();
    assert!(
        prompt_texts(&third)
            .iter()
            .any(|text| text.contains("rejoined"))
    );
    assert!(
        prompt_texts(&third)
            .iter()
            .all(|text| !text.contains("private after leave"))
    );
    assert!(last_position(&third).0 > last_first.0);
    assert!(
        third
            .iter()
            .any(|item| matches!(item, ReplayItem::TranscriptUsage { .. }))
    );
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn rewind_keeps_emitted_records_and_emits_new_facts() {
    let _lock = crate::storage::lock_test_env();
    let provider = Scripted::new(vec![
        text_turn("first reply", 1, 1),
        text_turn("after rewind reply", 2, 2),
    ]);
    let mut h = harness(provider).await;
    let selector = SeatSelector {
        swarm: h.swarm,
        seat: h.seat,
    };
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    submit_send(&h.gov, selector, OpId::from_bytes([24; 16]), "first").await;
    await_done(&mut h.events).await;
    let first = collect_turn(&mut reader).await;
    let last_first = last_position(&first);
    {
        let mut agent = h.agent.lock().await;
        agent.rewind_to_message(1).unwrap();
    }
    submit_send(&h.gov, selector, OpId::from_bytes([25; 16]), "after rewind").await;
    await_done(&mut h.events).await;
    let second = collect_turn(&mut reader).await;
    task.abort();
    assert!(
        prompt_texts(&second)
            .iter()
            .any(|text| text.contains("after rewind"))
    );
    assert!(
        second
            .iter()
            .any(|item| matches!(item, ReplayItem::TranscriptTurnEnd { .. }))
    );
    assert!(last_position(&second).0 > last_first.0);
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn daemon_death_mid_turn_keeps_emitted_records_without_end() {
    let _lock = crate::storage::lock_test_env();
    let started = Arc::new(AtomicBool::new(false));
    let provider = Scripted::new(vec![
        Step::Block {
            started: started.clone(),
            release: None,
            events: Vec::new(),
        },
        text_turn("resumed reply", 1, 1),
    ]);
    let h = harness(provider).await;
    let Harness {
        home,
        _home,
        agent,
        sessions,
        gov,
        swarm,
        seat,
        session,
        events: _,
    } = h;
    let selector = SeatSelector { swarm, seat };
    let (mut reader, task) = subscribe(&gov, &session, swarm).await;
    submit_send(&gov, selector, OpId::from_bytes([26; 16]), "crash me").await;
    await_flag(&started).await;
    let prompt = next_transcript(&mut reader).await;
    assert!(matches!(prompt, ReplayItem::TranscriptPrompt { .. }));
    task.abort();
    let _ = task.await;
    drop(reader);
    drop(gov);
    let _ = crate::turn_cancel_registry::force_stop(&session);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let gov = Governance::open(home.path(), sessions.clone(), context()).unwrap();
    let mut events = insert_member(&gov, &session).await;
    let Reply::Snapshot(snapshot) = tests::request(&gov, CLIENT, Request::Inspect { swarm }).await
    else {
        panic!("expected a snapshot");
    };
    let request = Request::Subscribe {
        swarm,
        after: snapshot.cursor,
        transcript: Vec::new(),
    };
    let (mut reader, task) = tests::stream(&gov, CLIENT, &request).await;
    await_observed(&session).await;
    let replayed = next_transcript(&mut reader).await;
    assert_eq!(replayed, prompt);
    assert!(
        optional_transcript(&mut reader, Duration::from_millis(400))
            .await
            .is_none()
    );
    submit_send(&gov, selector, OpId::from_bytes([27; 16]), "resumed").await;
    await_done(&mut events).await;
    let resumed = collect_turn(&mut reader).await;
    task.abort();
    assert!(
        prompt_texts(&resumed)
            .iter()
            .any(|text| text.contains("resumed"))
    );
    assert!(
        resumed
            .iter()
            .any(|item| matches!(item, ReplayItem::TranscriptTurnEnd { .. }))
    );
    drop(agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn failed_append_leaves_gap_and_turn_continues() {
    let _lock = crate::storage::lock_test_env();
    let provider = Scripted::new(vec![
        text_turn("lost reply", 1, 1),
        text_turn("kept reply", 2, 2),
    ]);
    let mut h = harness(provider).await;
    let selector = SeatSelector {
        swarm: h.swarm,
        seat: h.seat,
    };
    let (_reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    let journal = h
        .home
        .path()
        .join("governance")
        .join("transcript")
        .join(format!("{}.jsonl", h.swarm.0));
    std::fs::create_dir(&journal).unwrap();
    submit_send(&h.gov, selector, OpId::from_bytes([28; 16]), "lost").await;
    await_done(&mut h.events).await;
    task.abort();
    std::fs::remove_dir(&journal).unwrap();
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    submit_send(&h.gov, selector, OpId::from_bytes([29; 16]), "kept").await;
    await_done(&mut h.events).await;
    let gap = next_transcript(&mut reader).await;
    assert!(matches!(
        gap,
        ReplayItem::TranscriptGap { seat, resume_after: Position(1) } if seat == h.seat
    ));
    let items = collect_turn(&mut reader).await;
    task.abort();
    assert!(
        prompt_texts(&items)
            .iter()
            .any(|text| text.contains("kept"))
    );
    assert!(items.iter().any(|item| matches!(
        item,
        ReplayItem::TranscriptTurnEnd {
            stop_reason: TurnStop::Completed,
            ..
        }
    )));
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn governance_stop_mid_turn_closes_with_interrupted_end() {
    let _lock = crate::storage::lock_test_env();
    let started = Arc::new(AtomicBool::new(false));
    let provider = Scripted::new(vec![Step::Block {
        started: started.clone(),
        release: None,
        events: Vec::new(),
    }]);
    let h = harness(provider).await;
    let selector = SeatSelector {
        swarm: h.swarm,
        seat: h.seat,
    };
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    submit_send(&h.gov, selector, OpId::from_bytes([30; 16]), "long turn").await;
    await_flag(&started).await;
    assert!(matches!(
        next_transcript(&mut reader).await,
        ReplayItem::TranscriptPrompt { .. }
    ));
    assert!(matches!(
        tests::request(
            &h.gov,
            CLIENT,
            Request::Submit {
                op: OpId::from_bytes([31; 16]),
                seat: selector,
                command: Command::Stop {},
            },
        )
        .await,
        Reply::Submitted {
            outcome: SubmitOutcome::Receipt(_)
        }
    ));
    h.gov.swarm.members.write().await.remove(&h.session);
    h.gov.swarm.swarms_by_id.write().await.remove("native");
    crate::server::harness_listener::federation::governance::member_left("native", &h.session);
    let end = next_transcript(&mut reader).await;
    task.abort();
    assert!(matches!(
        end,
        ReplayItem::TranscriptTurnEnd {
            stop_reason: TurnStop::Interrupted,
            ..
        }
    ));
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn user_cancel_mid_turn_emits_interrupted_end() {
    let _lock = crate::storage::lock_test_env();
    let started = Arc::new(AtomicBool::new(false));
    let provider = Scripted::new(vec![Step::Block {
        started: started.clone(),
        release: None,
        events: Vec::new(),
    }]);
    let h = harness(provider).await;
    let selector = SeatSelector {
        swarm: h.swarm,
        seat: h.seat,
    };
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    submit_send(&h.gov, selector, OpId::from_bytes([32; 16]), "cancel me").await;
    await_flag(&started).await;
    assert!(matches!(
        next_transcript(&mut reader).await,
        ReplayItem::TranscriptPrompt { .. }
    ));
    h.gov.swarm.members.write().await.remove(&h.session);
    h.gov.swarm.swarms_by_id.write().await.remove("native");
    crate::server::harness_listener::federation::governance::member_left("native", &h.session);
    crate::turn_cancel_registry::mark_interruption(
        &h.session,
        crate::turn_cancel_registry::TurnInterruptionReason::Cancel,
    );
    for signal in crate::turn_cancel_registry::active_turn_signals(&h.session) {
        signal.fire();
    }
    let end = next_transcript(&mut reader).await;
    task.abort();
    assert!(matches!(
        end,
        ReplayItem::TranscriptTurnEnd {
            stop_reason: TurnStop::Interrupted,
            ..
        }
    ));
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn activation_mid_turn_without_new_messages_emits_turn_end_without_usage() {
    let _lock = crate::storage::lock_test_env();
    let started = Arc::new(AtomicBool::new(false));
    let provider = Scripted::new(vec![Step::Block {
        started: started.clone(),
        release: None,
        events: Vec::new(),
    }]);
    let h = harness(provider).await;
    let selector = SeatSelector {
        swarm: h.swarm,
        seat: h.seat,
    };
    submit_send(&h.gov, selector, OpId::from_bytes([41; 16]), "no new facts").await;
    await_flag(&started).await;
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    crate::turn_cancel_registry::mark_interruption(
        &h.session,
        crate::turn_cancel_registry::TurnInterruptionReason::Cancel,
    );
    for signal in crate::turn_cancel_registry::active_turn_signals(&h.session) {
        signal.fire();
    }
    let end = next_transcript(&mut reader).await;
    assert!(matches!(
        end,
        ReplayItem::TranscriptTurnEnd {
            stop_reason: TurnStop::Interrupted,
            ..
        }
    ));
    assert!(
        optional_transcript(&mut reader, Duration::from_millis(300))
            .await
            .is_none()
    );
    task.abort();
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn supervisor_force_stop_closes_observed_turn_exactly_once() {
    let _lock = crate::storage::lock_test_env();
    let started = Arc::new(AtomicBool::new(false));
    let provider = Scripted::new(vec![Step::Block {
        started: started.clone(),
        release: None,
        events: Vec::new(),
    }]);
    let h = harness(provider).await;
    let selector = SeatSelector {
        swarm: h.swarm,
        seat: h.seat,
    };
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    submit_send(&h.gov, selector, OpId::from_bytes([42; 16]), "force me").await;
    await_flag(&started).await;
    assert!(matches!(
        next_transcript(&mut reader).await,
        ReplayItem::TranscriptPrompt { .. }
    ));
    assert!(crate::turn_cancel_registry::force_stop(&h.session));
    let end = next_transcript(&mut reader).await;
    assert!(matches!(
        end,
        ReplayItem::TranscriptTurnEnd {
            stop_reason: TurnStop::Interrupted,
            ..
        }
    ));
    assert!(
        optional_transcript(&mut reader, Duration::from_millis(400))
            .await
            .is_none()
    );
    task.abort();
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn reload_suspension_emits_no_end_and_resume_closes_once() {
    let _lock = crate::storage::lock_test_env();
    let started = Arc::new(AtomicBool::new(false));
    let provider = Scripted::new(vec![
        Step::Block {
            started: started.clone(),
            release: None,
            events: Vec::new(),
        },
        text_turn("resumed reply", 4, 2),
    ]);
    let mut h = harness(provider).await;
    let selector = SeatSelector {
        swarm: h.swarm,
        seat: h.seat,
    };
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    submit_send(&h.gov, selector, OpId::from_bytes([33; 16]), "reload me").await;
    await_flag(&started).await;
    assert!(matches!(
        next_transcript(&mut reader).await,
        ReplayItem::TranscriptPrompt { .. }
    ));
    crate::turn_cancel_registry::mark_interruption(
        &h.session,
        crate::turn_cancel_registry::TurnInterruptionReason::Reload,
    );
    for signal in crate::turn_cancel_registry::active_turn_signals(&h.session) {
        signal.fire();
    }
    await_done(&mut h.events).await;
    assert!(
        optional_transcript(&mut reader, Duration::from_millis(400))
            .await
            .is_none()
    );
    submit_send(&h.gov, selector, OpId::from_bytes([34; 16]), "resume").await;
    await_done(&mut h.events).await;
    let resumed = collect_turn(&mut reader).await;
    task.abort();
    assert!(
        prompt_texts(&resumed)
            .iter()
            .any(|text| text.contains("resume"))
    );
    assert_eq!(
        resumed
            .iter()
            .filter(|item| matches!(item, ReplayItem::TranscriptTurnEnd { .. }))
            .count(),
        1
    );
    assert!(
        resumed
            .iter()
            .any(|item| matches!(item, ReplayItem::TranscriptUsage { .. }))
    );
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn failed_turn_emits_error_and_failed_end() {
    let _lock = crate::storage::lock_test_env();
    let provider = Scripted::new(vec![Step::Error("provider exploded".into())]);
    let h = harness(provider).await;
    let selector = SeatSelector {
        swarm: h.swarm,
        seat: h.seat,
    };
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    submit_send(&h.gov, selector, OpId::from_bytes([35; 16]), "fail").await;
    assert!(matches!(
        next_transcript(&mut reader).await,
        ReplayItem::TranscriptPrompt { .. }
    ));
    let error = next_transcript(&mut reader).await;
    assert!(matches!(
        error,
        ReplayItem::TranscriptTurnError { ref message, .. } if message.contains("provider exploded")
    ));
    let end = next_transcript(&mut reader).await;
    task.abort();
    assert!(matches!(
        end,
        ReplayItem::TranscriptTurnEnd {
            stop_reason: TurnStop::Failed,
            ..
        }
    ));
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn usage_attributed_to_model_that_ran_each_turn() {
    let _lock = crate::storage::lock_test_env();
    let provider = Scripted::new(vec![text_turn("first", 10, 2), text_turn("second", 20, 3)]);
    provider.set_model("model-a");
    let mut h = harness(provider.clone()).await;
    let selector = SeatSelector {
        swarm: h.swarm,
        seat: h.seat,
    };
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    submit_send(&h.gov, selector, OpId::from_bytes([36; 16]), "one").await;
    await_done(&mut h.events).await;
    let first = collect_turn(&mut reader).await;
    provider.set_model("model-b");
    submit_send(&h.gov, selector, OpId::from_bytes([37; 16]), "two").await;
    await_done(&mut h.events).await;
    let second = collect_turn(&mut reader).await;
    task.abort();
    let model = |items: &[ReplayItem]| {
        items.iter().find_map(|item| match item {
            ReplayItem::TranscriptUsage {
                model,
                input_tokens,
                output_tokens,
                ..
            } => Some((model.clone(), *input_tokens, *output_tokens)),
            _ => None,
        })
    };
    assert_eq!(model(&first), Some((Some("model-a".to_owned()), 10, 2)));
    assert_eq!(model(&second), Some((Some("model-b".to_owned()), 20, 3)));
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn non_seat_and_seat_sessions_have_no_turn_end_display_rows() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = HomeGuard::set(home.path());
    let provider = Scripted::new(vec![text_turn("hello back", 3, 1)]);
    let mut agent = Agent::new(provider, Registry::empty());
    agent.set_memory_enabled(false);
    let session_id = agent.session_id().to_owned();
    agent.run_once("hello").await.unwrap();
    agent.persist_session_now().unwrap();
    let session = crate::session::Session::load(&session_id).unwrap();
    assert!(!session.replay_events().iter().any(|event| matches!(
        &event.kind,
        crate::session::StoredReplayEventKind::DisplayMessage { role, .. } if role == "turn_end"
    )));
    assert!(!home.path().join("governance").exists());
    let timeline = crate::replay::export_timeline(&session);
    assert!(!timeline.iter().any(|event| matches!(
        &event.kind,
        crate::replay::TimelineEventKind::DisplayMessage { role, .. } if role == "turn_end"
    )));
    drop(agent);
    let provider = Scripted::new(vec![text_turn("seat reply", 1, 1)]);
    let mut h = harness(provider).await;
    let selector = SeatSelector {
        swarm: h.swarm,
        seat: h.seat,
    };
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    submit_send(&h.gov, selector, OpId::from_bytes([38; 16]), "seat").await;
    await_done(&mut h.events).await;
    let _items = collect_turn(&mut reader).await;
    task.abort();
    {
        let mut agent = h.agent.lock().await;
        agent.persist_session_now().unwrap();
    }
    let seat_session = crate::session::Session::load(&h.session).unwrap();
    assert!(!seat_session.replay_events().iter().any(|event| matches!(
        &event.kind,
        crate::session::StoredReplayEventKind::DisplayMessage { role, .. } if role == "turn_end"
    )));
    let timeline = crate::replay::export_timeline(&seat_session);
    assert!(!timeline.iter().any(|event| matches!(
        &event.kind,
        crate::replay::TimelineEventKind::DisplayMessage { role, .. } if role == "turn_end"
    )));
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn two_governance_instances_keep_separate_observed_seats() {
    let _lock = crate::storage::lock_test_env();
    super::transcript::reset_for_test();
    let root = tempfile::tempdir().unwrap();
    let _home = HomeGuard::set(root.path());
    let provider_a = Scripted::new(vec![text_turn("first instance reply", 1, 1)]);
    let provider_b = Scripted::new(vec![text_turn("second instance reply", 2, 2)]);
    let mut agent_a = Agent::new(provider_a, Registry::empty());
    let mut agent_b = Agent::new(provider_b, Registry::empty());
    agent_a.set_memory_enabled(false);
    agent_b.set_memory_enabled(false);
    let session_a = agent_a.session_id().to_owned();
    let session_b = agent_b.session_id().to_owned();
    let agent_a = Arc::new(Mutex::new(agent_a));
    let agent_b = Arc::new(Mutex::new(agent_b));
    let home_a = root.path().join("a");
    let home_b = root.path().join("b");
    let gov_a = tests::setup(
        &home_a,
        Arc::new(SessionManager::from_agents(
            [(session_a.clone(), agent_a.clone())].into(),
        )),
    );
    let gov_b = tests::setup(
        &home_b,
        Arc::new(SessionManager::from_agents(
            [(session_b.clone(), agent_b.clone())].into(),
        )),
    );
    for (gov, home) in [(&gov_a, &home_a), (&gov_b, &home_b)] {
        enroll(
            home,
            CLIENT,
            "controller".parse().unwrap(),
            ["mission".parse().unwrap()].into(),
            ["mission".parse().unwrap()].into(),
            [("mission".parse().unwrap(), "native".to_owned())].into(),
        )
        .unwrap();
        let _ = gov;
    }
    let mut events_a = insert_member(&gov_a, &session_a).await;
    let mut events_b = insert_member(&gov_b, &session_b).await;
    let swarm_a = tests::ensured(&gov_a).await;
    let swarm_b = tests::ensured(&gov_b).await;
    let seat = |snapshot: Snapshot| snapshot.seats[0].id;
    let Reply::Snapshot(snapshot_a) =
        tests::request(&gov_a, CLIENT, Request::Inspect { swarm: swarm_a }).await
    else {
        panic!("expected a snapshot");
    };
    let Reply::Snapshot(snapshot_b) =
        tests::request(&gov_b, CLIENT, Request::Inspect { swarm: swarm_b }).await
    else {
        panic!("expected a snapshot");
    };
    let seat_a = seat(snapshot_a);
    let seat_b = seat(snapshot_b);
    let (mut reader_a, task_a) = subscribe(&gov_a, &session_a, swarm_a).await;
    let (mut reader_b, task_b) = subscribe(&gov_b, &session_b, swarm_b).await;
    assert!(super::transcript::session_observed(&session_a));
    assert!(super::transcript::session_observed(&session_b));
    submit_send(
        &gov_a,
        SeatSelector {
            swarm: swarm_a,
            seat: seat_a,
        },
        OpId::from_bytes([39; 16]),
        "instance a",
    )
    .await;
    submit_send(
        &gov_b,
        SeatSelector {
            swarm: swarm_b,
            seat: seat_b,
        },
        OpId::from_bytes([40; 16]),
        "instance b",
    )
    .await;
    await_done(&mut events_a).await;
    await_done(&mut events_b).await;
    let items_a = collect_turn(&mut reader_a).await;
    let items_b = collect_turn(&mut reader_b).await;
    task_a.abort();
    task_b.abort();
    assert!(
        prompt_texts(&items_a)
            .iter()
            .any(|text| text.contains("instance a"))
    );
    assert!(
        prompt_texts(&items_a)
            .iter()
            .all(|text| !text.contains("instance b"))
    );
    assert!(
        prompt_texts(&items_b)
            .iter()
            .any(|text| text.contains("instance b"))
    );
    assert!(
        prompt_texts(&items_b)
            .iter()
            .all(|text| !text.contains("instance a"))
    );
    drop(agent_a);
    drop(agent_b);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn shown_user_response_answer_is_emitted_as_message() {
    let _lock = crate::storage::lock_test_env();
    let provider = Scripted::new(vec![text_turn("unused", 1, 1)]);
    let mut h = harness(provider).await;
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    {
        let mut agent = h.agent.lock().await;
        agent.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: "question".into(),
                cache_control: None,
            }],
        );
        agent.add_message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "call-1".into(),
                name: "user_response".into(),
                input: serde_json::json!({"content": "# Answer\n\n**Markdown**"}),
                thought_signature: None,
            }],
        );
        agent.add_message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "call-1".into(),
                content: "Shown to the user.".into(),
                is_error: Some(false),
            }],
        );
    }
    let prompt = next_transcript(&mut reader).await;
    let call = next_transcript(&mut reader).await;
    let message = next_transcript(&mut reader).await;
    let extra = optional_transcript(&mut reader, Duration::from_millis(300)).await;
    task.abort();
    assert!(
        matches!(&prompt, ReplayItem::TranscriptPrompt { text, .. } if text == "question"),
        "{prompt:?}"
    );
    assert!(
        matches!(
            &call,
            ReplayItem::TranscriptToolCall { name, output, .. }
                if name == "user_response" && output == "Shown to the user."
        ),
        "{call:?}"
    );
    assert!(
        matches!(&message, ReplayItem::TranscriptMessage { text, .. }
            if text == "# Answer\n\n**Markdown**"),
        "{message:?}"
    );
    assert!(extra.is_none(), "unexpected item {extra:?}");
    drop(h.agent);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn shown_user_response_answer_survives_assistant_commentary() {
    let _lock = crate::storage::lock_test_env();
    let provider = Scripted::new(vec![text_turn("unused", 1, 1)]);
    let mut h = harness(provider).await;
    let (mut reader, task) = subscribe(&h.gov, &h.session, h.swarm).await;
    {
        let mut agent = h.agent.lock().await;
        agent.add_message(
            Role::User,
            vec![ContentBlock::Text {
                text: "question".into(),
                cache_control: None,
            }],
        );
        agent.add_message(
            Role::Assistant,
            vec![
                ContentBlock::Text {
                    text: "Let me answer.".into(),
                    cache_control: None,
                },
                ContentBlock::ToolUse {
                    id: "call-1".into(),
                    name: "user_response".into(),
                    input: serde_json::json!({"content": "# Answer"}),
                    thought_signature: None,
                },
            ],
        );
        agent.add_message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "call-1".into(),
                content: "Shown to the user.".into(),
                is_error: None,
            }],
        );
    }
    let prompt = next_transcript(&mut reader).await;
    let commentary = next_transcript(&mut reader).await;
    let call = next_transcript(&mut reader).await;
    let message = next_transcript(&mut reader).await;
    let extra = optional_transcript(&mut reader, Duration::from_millis(300)).await;
    task.abort();
    assert!(
        matches!(&prompt, ReplayItem::TranscriptPrompt { text, .. } if text == "question"),
        "{prompt:?}"
    );
    assert!(
        matches!(&commentary, ReplayItem::TranscriptMessage { text, .. }
            if text == "Let me answer."),
        "{commentary:?}"
    );
    assert!(
        matches!(&call, ReplayItem::TranscriptToolCall { name, .. }
            if name == "user_response"),
        "{call:?}"
    );
    assert!(
        matches!(&message, ReplayItem::TranscriptMessage { text, .. } if text == "# Answer"),
        "{message:?}"
    );
    assert!(extra.is_none(), "unexpected item {extra:?}");
    drop(h.agent);
}
