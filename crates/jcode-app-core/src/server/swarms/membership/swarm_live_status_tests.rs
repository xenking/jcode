use super::tests::swarm_member;
use super::update_member_status;
use crate::protocol::ServerEvent;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

#[test]
fn live_status_coalesced_changes_retain_only_affected_workers() {
    use super::super::live_status::*;
    let ids = ["scope-active-a", "scope-active-b", "scope-unchanged"];
    for id in ids {
        begin(id);
    }
    let mut changes = subscribe_changes();
    let start = *changes.borrow_and_update();
    let event = ServerEvent::ConnectionPhase {
        phase: "streaming".into(),
    };
    observe(ids[0], &event);
    observe(ids[1], &event);
    let end = *changes.borrow_and_update();
    let dirty = changed_sessions(start, end);
    assert!(dirty.contains(&ids[0].into()));
    assert!(dirty.contains(&ids[1].into()));
    assert!(!dirty.contains(&ids[2].into()));
    observe(ids[1], &event);
    let now = *changes.borrow_and_update();
    let since = changed_sessions(end, now);
    assert!(!since.iter().any(|id| ids.contains(&id.as_str())));
    for id in ids {
        forget(id);
    }
}

#[tokio::test]
async fn live_status_fanout_projects_worker_events_into_broadcast() {
    check_live_status_fanout("live-status-projection-realtime", Duration::from_secs(5)).await;
}

pub(super) async fn check_live_status_fanout(sid: &str, usage_timeout: Duration) {
    static FANOUT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = FANOUT.lock().await;
    let (worker, mut rx) = swarm_member(sid, "agent", true);
    let members = Arc::new(RwLock::new(HashMap::from([(sid.to_string(), worker)])));
    let swarms = Arc::new(RwLock::new(HashMap::from([(
        "swarm-1".into(),
        HashSet::from([sid.to_string()]),
    )])));
    update_member_status(sid, "running", None, &members, &swarms, None, None, None).await;
    for event in [
        ServerEvent::ConnectionType {
            cache: None,
            connection: "sse".into(),
        },
        ServerEvent::ConnectionPhase {
            phase: "streaming".into(),
        },
        ServerEvent::TokenUsage {
            prompt_tokens: None,
            response_only: false,
            pricing: None,
            cache_write_ttls: None,
            output_tps_milli: None,
            input: 123,
            output: 45,
            cache_read_input: Some(999),
            cache_creation_input: None,
            effective_budget: None,
        },
        ServerEvent::ToolStart {
            id: "call".into(),
            name: "bash".into(),
        },
        ServerEvent::ToolInput {
            id: Some("call".into()),
            delta: r#"{"intent":"Check telemetry"}"#.into(),
        },
        ServerEvent::ToolExec {
            id: "call".into(),
            name: "bash".into(),
        },
    ] {
        super::super::fanout_session_event(&members, sid, event).await;
    }
    super::broadcast_swarm_status_now(vec![sid.into()], &members).await;
    let mut projected = None;
    while let Ok(event) = rx.try_recv() {
        if let ServerEvent::SwarmStatus { members } = event {
            projected = members[0].runtime.live_status.clone();
        }
    }
    let live = projected.expect("live status included in actual wire event");
    assert_eq!(live.phase, "running_tool");
    assert_eq!(live.input_tokens, Some(123));
    assert_eq!(live.output_tokens, Some(45));
    assert_eq!(live.connection_type.as_deref(), Some("sse"));
    assert_eq!(live.tool_intent.as_deref(), Some("Check telemetry"));
    let heartbeat_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let monitor = tokio::spawn(super::monitor_wait_status(members.clone(), swarms.clone()));
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    super::super::fanout_session_event(
        &members,
        sid,
        ServerEvent::TokenUsage {
            prompt_tokens: None,
            response_only: false,
            pricing: None,
            cache_write_ttls: None,
            output_tps_milli: None,
            input: 124,
            output: 46,
            cache_read_input: None,
            cache_creation_input: None,
            effective_budget: None,
        },
    )
    .await;
    let deadline = heartbeat_deadline.min(tokio::time::Instant::now() + usage_timeout);
    loop {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("usage change must arrive before the heartbeat")
            .expect("swarm status channel closed");
        if let ServerEvent::SwarmStatus { members } = event
            && members[0]
                .runtime
                .live_status
                .as_ref()
                .and_then(|s| s.input_tokens)
                == Some(124)
        {
            break;
        }
    }
    assert!(
        tokio::time::Instant::now() < heartbeat_deadline,
        "usage change broadcasts immediately rather than waiting for heartbeat"
    );
    monitor.abort();
    update_member_status(
        sid,
        "stopped",
        Some("User requested stop".into()),
        &members,
        &swarms,
        None,
        None,
        None,
    )
    .await;
    let stopped = super::super::live_status::snapshot(sid).unwrap();
    assert_eq!(stopped.phase, "stopped");
    assert_eq!(stopped.stop_reason.as_deref(), Some("User requested stop"));
    assert!(stopped.tool_name.is_none());
    update_member_status(
        sid,
        "stopped",
        Some("Owner intervention needed".into()),
        &members,
        &swarms,
        None,
        None,
        None,
    )
    .await;
    assert_eq!(
        super::super::live_status::snapshot(sid)
            .unwrap()
            .stop_reason
            .as_deref(),
        Some("Owner intervention needed")
    );
    // Late queued events cannot revive the finished turn.
    super::super::fanout_session_event(
        &members,
        sid,
        ServerEvent::TextDelta {
            text: "late".into(),
        },
    )
    .await;
    assert_eq!(
        super::super::live_status::snapshot(sid).unwrap().phase,
        "stopped"
    );
    super::super::live_status::begin(sid);
    let restarted = super::super::live_status::snapshot(sid).unwrap();
    assert!(restarted.connection_type.is_none());
    assert!(restarted.input_tokens.is_none());
    let mut todos = crate::bus::TodoEvent {
        session_id: sid.into(),
        todos: vec![crate::todo::TodoItem {
            id: "login".into(),
            content: "Authenticate".into(),
            status: "pending".into(),
            requires_user_auth: Some(crate::todo::TodoUserAuth {
                reason: "Required data is permanently unavailable".into(),
            }),
            ..Default::default()
        }],
    };
    super::super::background_tasks::dispatch_swarm_todo_progress(&todos, &members, &swarms).await;
    update_member_status(sid, "ready", None, &members, &swarms, None, None, None).await;
    super::broadcast_swarm_status_now(vec![sid.into()], &members).await;
    let latest = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            ServerEvent::SwarmStatus { members } => Some(members[0].runtime.clone()),
            _ => None,
        })
        .last()
        .unwrap();
    assert!(
        latest
            .wait_reason
            .as_deref()
            .unwrap()
            .contains("Required data is permanently unavailable")
    );
    assert_eq!(latest.todo_statuses, vec!["requires_user_auth"]);
    todos.todos.push(crate::todo::TodoItem {
        id: "independent".into(),
        content: "Run tests".into(),
        status: "in_progress".into(),
        ..Default::default()
    });
    super::super::background_tasks::dispatch_swarm_todo_progress(&todos, &members, &swarms).await;
    update_member_status(sid, "running", None, &members, &swarms, None, None, None).await;
    super::broadcast_swarm_status_now(vec![sid.into()], &members).await;
    let latest = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            ServerEvent::SwarmStatus { members } => Some(members[0].runtime.clone()),
            _ => None,
        })
        .last()
        .unwrap();
    assert!(latest.wait_reason.is_none());
    assert_eq!(latest.live_status.unwrap().phase, "sending");
    super::super::live_status::forget(sid);
}

#[tokio::test]
async fn live_update_reaches_sibling_attachments_in_the_affected_swarm() {
    use super::super::live_status;
    use tokio::sync::mpsc;

    let id = "scope-updating-worker";
    let peer = "scope-watching-sibling";
    let (mut worker, mut own) = swarm_member(id, "agent", true);
    let (mut sibling, _) = swarm_member(peer, "agent", false);
    let (first, mut one) = mpsc::unbounded_channel();
    let (second, mut two) = mpsc::unbounded_channel();
    sibling.event_txs = HashMap::from([("one".into(), first), ("two".into(), second)]);
    worker.status = "running".into();
    live_status::begin(id);
    let members = Arc::new(RwLock::new(HashMap::from([
        (id.to_string(), worker),
        (peer.to_string(), sibling),
    ])));
    let swarms = Arc::new(RwLock::new(HashMap::from([(
        "swarm-1".into(),
        HashSet::from([id.to_string(), peer.to_string()]),
    )])));
    let monitor = tokio::spawn(super::monitor_wait_status(members, swarms));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    // The immediate heartbeat also establishes that the monitor is listening.
    for rx in [&mut own, &mut one, &mut two] {
        tokio::time::timeout_at(deadline, rx.recv())
            .await
            .unwrap()
            .unwrap();
    }
    live_status::observe(
        id,
        &ServerEvent::ConnectionPhase {
            phase: "streaming".into(),
        },
    );
    for rx in [&mut own, &mut one, &mut two] {
        loop {
            let event = tokio::time::timeout_at(deadline, rx.recv())
                .await
                .unwrap()
                .unwrap();
            if let ServerEvent::SwarmStatus { members } = event
                && members.iter().any(|m| {
                    m.session_id == id
                        && m.runtime.live_status.as_ref().is_some_and(|live| {
                            live.connection_phase.as_deref() == Some("streaming")
                        })
                })
            {
                break;
            }
        }
    }
    monitor.abort();
    live_status::forget(id);
}
