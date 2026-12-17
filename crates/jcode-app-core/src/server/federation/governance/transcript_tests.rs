use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use jcode_federation_types::{
    OpId, decode_frame, encode_frame, frame_len,
    governance::{
        Command, Position, ReplayItem, Reply, SeatId, SeatSelector, SubmitOutcome,
        TranscriptResume, TurnStop,
    },
};
use tokio::{
    io::{AsyncReadExt, DuplexStream},
    sync::{RwLock, broadcast, mpsc},
};

use super::tests::CLIENT;
use super::*;
use crate::{
    agent::Agent,
    message::{Message, StreamEvent, ToolDefinition},
    protocol::ServerEvent,
    provider::{EventStream, Provider},
    server::{SwarmMember, session_manager::SessionManager},
    tool::Registry,
};

const TURN_OP: OpId = OpId::from_bytes([9; 16]);
const SECOND_OP: OpId = OpId::from_bytes([10; 16]);
const WATCHER: Credential = Credential::Local(OpId::from_bytes([13; 16]));

#[derive(Clone)]
struct Scripted {
    calls: Arc<AtomicU64>,
}

impl Scripted {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Arc::new(AtomicU64::new(0)),
        })
    }
}

/// Turn one calls a tool then answers; later turns answer with a huge message.
fn turn_events(call: u64) -> Vec<StreamEvent> {
    if call == 0 {
        vec![
            StreamEvent::TextDelta("calling the probe".into()),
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
        ]
    } else if call == 1 {
        vec![
            StreamEvent::TextDelta("finished the probe".into()),
            StreamEvent::TokenUsage {
                input_tokens: Some(20),
                output_tokens: Some(3),
                cache_read_input_tokens: None,
                cache_creation_input_tokens: Some(0),
            },
            StreamEvent::MessageEnd {
                stop_reason: Some("end_turn".into()),
            },
        ]
    } else {
        let huge = "x".repeat(transcript::MAX_TEXT_BYTES + 128);
        vec![
            StreamEvent::TextDelta(huge),
            StreamEvent::TokenUsage {
                input_tokens: Some(5),
                output_tokens: Some(4),
                cache_read_input_tokens: None,
                cache_creation_input_tokens: None,
            },
            StreamEvent::MessageEnd {
                stop_reason: Some("end_turn".into()),
            },
        ]
    }
}

#[async_trait::async_trait]
impl Provider for Scripted {
    fn name(&self) -> &str {
        "governance-transcript-test"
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
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Box::pin(futures::stream::iter(
            turn_events(call).into_iter().map(Ok),
        )))
    }
}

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

async fn insert_member(gov: &Governance, session: &str) -> mpsc::UnboundedReceiver<ServerEvent> {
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

fn context() -> LiveTurnSwarmContext {
    LiveTurnSwarmContext::new(
        &Arc::new(RwLock::default()),
        &Arc::new(RwLock::default()),
        &Arc::new(RwLock::default()),
        &Arc::new(AtomicU64::new(1)),
        &broadcast::channel(16).0,
    )
}

async fn await_done(rx: &mut mpsc::UnboundedReceiver<ServerEvent>) {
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

async fn await_observed(session: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !super::transcript::session_observed(session) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("seat was not observed by the governance subscription");
}

async fn next_reply(client: &mut DuplexStream) -> Reply {
    tokio::time::timeout(Duration::from_secs(20), tests::reply(client))
        .await
        .expect("governance reply deadline")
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

async fn next_transcript(client: &mut DuplexStream) -> ReplayItem {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match next_reply(client).await {
                Reply::Replay { item } if transcript_kind(&item).is_some() => return item,
                _ => {}
            }
        }
    })
    .await
    .expect("transcript item deadline")
}

async fn collect_transcript(client: &mut DuplexStream, count: usize) -> Vec<ReplayItem> {
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        items.push(next_transcript(client).await);
    }
    items
}

async fn collect_turn(client: &mut DuplexStream) -> Vec<ReplayItem> {
    let mut items = Vec::new();
    loop {
        let item = next_transcript(client).await;
        let ended = matches!(item, ReplayItem::TranscriptTurnEnd { .. });
        items.push(item);
        if ended {
            break;
        }
    }
    if let Some(item) = optional_transcript(client, Duration::from_millis(600)).await {
        items.push(item);
    }
    items
}

async fn no_transcript(client: &mut DuplexStream, window: Duration) {
    let deadline = tokio::time::Instant::now() + window;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return;
        }
        match tokio::time::timeout(remaining, tests::reply(client)).await {
            Ok(Reply::Replay { item }) => assert!(
                transcript_kind(&item).is_none(),
                "unexpected transcript item: {item:?}"
            ),
            Ok(other) => panic!("unexpected reply: {other:?}"),
            Err(_) => return,
        }
    }
}

fn positions_after(items: &[ReplayItem], seats: &mut HashMap<SeatId, Position>) {
    for item in items {
        match item {
            ReplayItem::TranscriptPrompt { seat, position, .. }
            | ReplayItem::TranscriptMessage { seat, position, .. }
            | ReplayItem::TranscriptToolCall { seat, position, .. }
            | ReplayItem::TranscriptTurnEnd { seat, position, .. }
            | ReplayItem::TranscriptTurnError { seat, position, .. }
            | ReplayItem::TranscriptUsage { seat, position, .. } => {
                seats.insert(*seat, *position);
            }
            ReplayItem::TranscriptGap { .. } => {}
            _ => {}
        }
    }
}

fn resume_entries(positions: &HashMap<SeatId, Position>) -> Vec<TranscriptResume> {
    positions
        .iter()
        .map(|(seat, after)| TranscriptResume {
            seat: *seat,
            after: *after,
        })
        .collect()
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn governance_transcript_stream_resumes_restarts_and_caps_items() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = HomeGuard::set(home.path());
    let provider = Scripted::new();
    let mut agent = Agent::new(provider, Registry::empty());
    agent.set_memory_enabled(false);
    let session = agent.session_id().to_owned();
    let agent = Arc::new(Mutex::new(agent));
    let sessions = Arc::new(SessionManager::from_agents(
        [(session.clone(), agent.clone())].into(),
    ));
    let gov = tests::setup(home.path(), sessions.clone());
    let mut events = insert_member(&gov, &session).await;
    let swarm = tests::ensured(&gov).await;
    let Reply::Snapshot(snapshot) = tests::request(&gov, CLIENT, Request::Inspect { swarm }).await
    else {
        panic!("expected a snapshot");
    };
    assert_eq!(snapshot.seats.len(), 1);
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

    let subscribe = Request::Subscribe {
        swarm,
        after: snapshot.cursor,
        transcript: Vec::new(),
    };
    let (mut reader, reader_task) = tests::stream(&gov, CLIENT, &subscribe).await;
    await_observed(&session).await;
    let submission = Request::Submit {
        op: TURN_OP,
        seat: SeatSelector { swarm, seat },
        command: Command::Send {
            text: "probe the tool".into(),
        },
    };
    assert!(matches!(
        tests::request(&gov, CLIENT, submission).await,
        Reply::Submitted {
            outcome: SubmitOutcome::Receipt(_)
        }
    ));
    let collector = tokio::spawn(async move {
        let items = collect_turn(&mut reader).await;
        (reader, items)
    });
    await_done(&mut events).await;
    let (_reader, items) = collector.await.unwrap();

    let kinds: Vec<_> = items
        .iter()
        .map(|item| transcript_kind(item).expect("transcript item"))
        .collect();
    let index = |kind: &str| {
        kinds
            .iter()
            .position(|found| *found == kind)
            .unwrap_or_else(|| panic!("missing {kind} in {kinds:?}"))
    };
    assert!(
        index("prompt") < index("message")
            && index("message") < index("tool_call")
            && index("tool_call") < index("turn_end")
    );
    assert_eq!(kinds.last(), Some(&"usage"));
    let mut expected_position = 1;
    for item in &items {
        let (found_seat, position) = match item {
            ReplayItem::TranscriptPrompt { seat, position, .. }
            | ReplayItem::TranscriptMessage { seat, position, .. }
            | ReplayItem::TranscriptToolCall { seat, position, .. }
            | ReplayItem::TranscriptTurnEnd { seat, position, .. }
            | ReplayItem::TranscriptTurnError { seat, position, .. }
            | ReplayItem::TranscriptUsage { seat, position, .. } => (seat, position),
            other => panic!("not a transcript item: {other:?}"),
        };
        assert_eq!(*found_seat, seat);
        assert_eq!(position.0, expected_position);
        expected_position += 1;
    }
    let mut prompts = Vec::new();
    for item in &items {
        match item {
            ReplayItem::TranscriptPrompt { text, .. } => prompts.push(text.clone()),
            ReplayItem::TranscriptToolCall {
                call_id,
                name,
                is_error,
                ..
            } => {
                assert_eq!(call_id, "call-1");
                assert_eq!(name, "missing_probe");
                let _ = is_error;
            }
            ReplayItem::TranscriptTurnEnd { stop_reason, .. } => {
                assert_eq!(*stop_reason, TurnStop::Completed);
            }
            ReplayItem::TranscriptUsage {
                input_tokens,
                output_tokens,
                model,
                ..
            } => {
                assert_eq!(*input_tokens, 30);
                assert_eq!(*output_tokens, 5);
                let _ = model;
            }
            _ => {}
        }
    }
    assert!(
        prompts.iter().any(|text| {
            text.contains("Governance message from controller:") && text.contains("probe the tool")
        }),
        "prompts: {prompts:?}"
    );
    let json = serde_json::to_value(&Reply::Replay {
        item: items[0].clone(),
    })
    .unwrap();
    assert!(json["item"].get("cursor").is_none());
    assert_eq!(json["item"]["kind"], "transcript_prompt");
    assert_eq!(json["item"]["seat"], serde_json::to_value(seat).unwrap());

    // Reconnect from every position: the remainder arrives exactly once.
    for cut in 0..=items.len() {
        let mut positions = HashMap::new();
        positions_after(&items[..cut], &mut positions);
        let request = Request::Subscribe {
            swarm,
            after: snapshot.cursor,
            transcript: resume_entries(&positions),
        };
        let (mut client, task) = tests::stream(&gov, CLIENT, &request).await;
        let expected = &items[cut..];
        if expected.is_empty() {
            no_transcript(&mut client, Duration::from_millis(700)).await;
        } else {
            let got = collect_transcript(&mut client, expected.len()).await;
            assert_eq!(&got, expected, "reconnect cut {cut}");
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }
    reader_task.abort();
    assert!(reader_task.await.unwrap_err().is_cancelled());
    drop(gov);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Daemon restart: the durable journal continues at the same positions.
    let gov = Governance::open(home.path(), sessions, context()).unwrap();
    let mut events = insert_member(&gov, &session).await;
    for cut in 0..=items.len() {
        let mut positions = HashMap::new();
        positions_after(&items[..cut], &mut positions);
        let request = Request::Subscribe {
            swarm,
            after: snapshot.cursor,
            transcript: resume_entries(&positions),
        };
        let (mut client, task) = tests::stream(&gov, CLIENT, &request).await;
        let expected = &items[cut..];
        if expected.is_empty() {
            no_transcript(&mut client, Duration::from_millis(700)).await;
        } else {
            let got = collect_transcript(&mut client, expected.len()).await;
            assert_eq!(&got, expected, "restart reconnect cut {cut}");
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }

    // A second turn proves the item cap and position continuity.
    let last_before = positions_after_all(&items);
    let mut resume = HashMap::new();
    positions_after(&items, &mut resume);
    let last_before = resume.get(&seat).copied().unwrap_or(last_before);
    let Reply::Snapshot(snapshot) = tests::request(&gov, CLIENT, Request::Inspect { swarm }).await
    else {
        panic!("expected a snapshot");
    };
    let subscribe = Request::Subscribe {
        swarm,
        after: snapshot.cursor,
        transcript: resume_entries(&resume),
    };
    let (mut reader, reader_task) = tests::stream(&gov, CLIENT, &subscribe).await;
    await_observed(&session).await;
    let second = Request::Submit {
        op: SECOND_OP,
        seat: SeatSelector { swarm, seat },
        command: Command::Send {
            text: "big answer".into(),
        },
    };
    assert!(matches!(
        tests::request(&gov, CLIENT, second).await,
        Reply::Submitted {
            outcome: SubmitOutcome::Receipt(_)
        }
    ));
    let collector = tokio::spawn(async move {
        let items = collect_turn(&mut reader).await;
        (reader, items)
    });
    await_done(&mut events).await;
    let (_reader, second_items) = collector.await.unwrap();
    let first_position = second_items
        .iter()
        .find_map(|item| match item {
            ReplayItem::TranscriptPrompt { position, .. } => Some(position.0),
            _ => None,
        })
        .expect("second prompt");
    assert_eq!(first_position, last_before.0 + 1);
    let huge = second_items
        .iter()
        .find_map(|item| match item {
            ReplayItem::TranscriptMessage {
                text, truncated, ..
            } => Some((text.clone(), *truncated)),
            _ => None,
        })
        .expect("big message");
    assert!(huge.1);
    assert_eq!(huge.0.len(), transcript::MAX_TEXT_BYTES);
    reader_task.abort();
    assert!(reader_task.await.unwrap_err().is_cancelled());

    // A position the journal cannot serve gets a gap and the retained range.
    let mut positions = HashMap::new();
    positions_after(&items, &mut positions);
    positions_after(&second_items, &mut positions);
    let last = positions.get(&seat).copied().unwrap_or(Position(0));
    let ahead = vec![TranscriptResume {
        seat,
        after: Position(last.0 + 100),
    }];
    let request = Request::Subscribe {
        swarm,
        after: snapshot.cursor,
        transcript: ahead,
    };
    let (mut client, task) = tests::stream(&gov, CLIENT, &request).await;
    let gap = next_transcript(&mut client).await;
    assert!(matches!(
        gap,
        ReplayItem::TranscriptGap { seat: gap_seat, resume_after: Position(0) } if gap_seat == seat
    ));
    let first = next_transcript(&mut client).await;
    assert_eq!(first, items[0]);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());

    // A seat outside this swarm yields nothing; a known seat at its last
    // position is quiet.
    let rogue = SeatId(OpId::from_bytes([99; 16]));
    let quiet = vec![
        TranscriptResume {
            seat,
            after: Position(last.0),
        },
        TranscriptResume {
            seat: rogue,
            after: Position(9),
        },
    ];
    let request = Request::Subscribe {
        swarm,
        after: snapshot.cursor,
        transcript: quiet,
    };
    let (mut client, task) = tests::stream(&gov, CLIENT, &request).await;
    no_transcript(&mut client, Duration::from_millis(700)).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    drop(agent);
}

fn positions_after_all(items: &[ReplayItem]) -> Position {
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

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn governance_without_transcript_permission_gets_only_statuses() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = HomeGuard::set(home.path());
    let provider = Scripted::new();
    let mut agent = Agent::new(provider, Registry::empty());
    agent.set_memory_enabled(false);
    let session = agent.session_id().to_owned();
    let agent = Arc::new(Mutex::new(agent));
    let sessions = Arc::new(SessionManager::from_agents(
        [(session.clone(), agent.clone())].into(),
    ));
    let gov = tests::setup(home.path(), sessions);
    let mut events = insert_member(&gov, &session).await;
    let swarm = tests::ensured(&gov).await;
    enroll(
        home.path(),
        WATCHER,
        "watcher".parse().unwrap(),
        ["mission".parse().unwrap()].into(),
        Default::default(),
        [("mission".parse().unwrap(), "native".to_owned())].into(),
    )
    .unwrap();
    let Reply::Snapshot(snapshot) = tests::request(&gov, CLIENT, Request::Inspect { swarm }).await
    else {
        panic!("expected a snapshot");
    };
    let seat = snapshot.seats[0].id;
    let subscribe = Request::Subscribe {
        swarm,
        after: snapshot.cursor,
        transcript: Vec::new(),
    };
    let (mut watcher, watcher_task) = tests::stream(&gov, WATCHER, &subscribe).await;

    // Enroll CLIENT with transcript first, then revoke it before the turn.
    enroll(
        home.path(),
        CLIENT,
        "controller".parse().unwrap(),
        ["mission".parse().unwrap()].into(),
        ["mission".parse().unwrap()].into(),
        [("mission".parse().unwrap(), "native".to_owned())].into(),
    )
    .unwrap();
    let (mut revoked, revoked_task) = tests::stream(&gov, CLIENT, &subscribe).await;
    enroll(
        home.path(),
        CLIENT,
        "controller".parse().unwrap(),
        ["mission".parse().unwrap()].into(),
        Default::default(),
        [("mission".parse().unwrap(), "native".to_owned())].into(),
    )
    .unwrap();

    let submission = Request::Submit {
        op: TURN_OP,
        seat: SeatSelector { swarm, seat },
        command: Command::Send {
            text: "status only".into(),
        },
    };
    assert!(matches!(
        tests::request(&gov, CLIENT, submission).await,
        Reply::Submitted {
            outcome: SubmitOutcome::Receipt(_)
        }
    ));
    await_done(&mut events).await;

    // Raw frames from the never-granted watcher re-encode byte for byte as
    // the #84 reply set and never carry a transcript item.
    let mut saw_running = false;
    let mut saw_ready = false;
    tokio::time::timeout(Duration::from_secs(20), async {
        while !(saw_running && saw_ready) {
            let (raw, reply) = raw_reply(&mut watcher).await;
            assert_eq!(encode_frame(&reply).unwrap(), raw);
            let Reply::Replay { item } = &reply else {
                panic!("unexpected watcher reply: {reply:?}");
            };
            assert!(
                transcript_kind(item).is_none(),
                "watcher received transcript item: {item:?}"
            );
            if let ReplayItem::SeatStatus { status, .. } = item {
                saw_running |= *status == jcode_federation_types::governance::SeatStatus::Running;
                saw_ready |= *status == jcode_federation_types::governance::SeatStatus::Ready;
            }
        }
    })
    .await
    .expect("watcher never saw the turn statuses");

    // The revoked stream stays status-only.
    no_transcript(&mut revoked, Duration::from_millis(900)).await;
    watcher_task.abort();
    assert!(watcher_task.await.unwrap_err().is_cancelled());
    revoked_task.abort();
    assert!(revoked_task.await.unwrap_err().is_cancelled());
    drop(agent);
}

async fn raw_reply(client: &mut DuplexStream) -> (Vec<u8>, Reply) {
    let mut header = [0; 4];
    client.read_exact(&mut header).await.unwrap();
    let mut body = vec![0; frame_len(header).unwrap()];
    client.read_exact(&mut body).await.unwrap();
    let mut raw = header.to_vec();
    raw.extend_from_slice(&body);
    let reply: Reply = decode_frame(&body).unwrap();
    (raw, reply)
}
