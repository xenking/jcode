//! Image-bearing wake DMs to a worker whose turn is running.

use super::client_comm_tests::test_agent;
use super::handle_comm_message;
use crate::agent::Agent;
use crate::message::{ContentBlock, Role};
use crate::protocol::{CommDeliveryMode, ServerEvent};
use crate::server::{SessionInterruptQueues, SwarmMember};
use jcode_agent_runtime::SoftInterruptSource;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, atomic::AtomicU64};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock, broadcast, mpsc};

/// A temporary `JCODE_HOME` holding one saved session with one PNG.
struct ImageHome {
    dir: tempfile::TempDir,
    previous: Option<std::ffi::OsString>,
    image_id: String,
}

impl ImageHome {
    fn new() -> Self {
        use base64::Engine as _;
        let dir = tempfile::tempdir().expect("temp home");
        let previous = std::env::var_os("JCODE_HOME");
        crate::env::set_var("JCODE_HOME", dir.path());
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 3)
            .write_to(&mut png, image::ImageFormat::Png)
            .expect("encode png");
        let mut source = crate::session::Session::create_with_id("image-source".into(), None, None);
        source.add_message(
            Role::User,
            vec![
                ContentBlock::Text {
                    text: "screenshot".into(),
                    cache_control: None,
                },
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: base64::engine::general_purpose::STANDARD.encode(png.into_inner()),
                },
            ],
        );
        source.save().expect("save source session");
        let image_id = source.session_images().remove(0).image_id;
        Self {
            dir,
            previous,
            image_id,
        }
    }

    fn deferred_wakes(&self) -> usize {
        std::fs::read_dir(self.dir.path().join("deferred-wakes")).map_or(0, |dir| dir.count())
    }
}

impl Drop for ImageHome {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(home) => crate::env::set_var("JCODE_HOME", home),
            None => crate::env::remove_var("JCODE_HOME"),
        }
    }
}

fn member(session_id: &str, name: &str, role: &str) -> SwarmMember {
    SwarmMember {
        session_id: session_id.to_string(),
        event_tx: mpsc::unbounded_channel().0,
        event_txs: HashMap::new(),
        working_dir: None,
        swarm_id: Some("swarm-test".to_string()),
        swarm_enabled: true,
        status: "running".to_string(),
        detail: None,
        friendly_name: Some(name.to_string()),
        report_back_to_session_id: None,
        latest_completion_report: None,
        role: role.to_string(),
        joined_at: Instant::now(),
        last_status_change: Instant::now(),
        is_headless: true,
        output_tail: None,
        todo_progress: None,
        todo_items: Vec::new(),
        runtime: crate::protocol::SwarmMemberRuntime::default(),
        task_label: None,
    }
}

fn image_messages(agent: &Agent) -> usize {
    agent
        .iter_messages()
        .filter(|message| {
            message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Image { .. }))
        })
        .count()
}

struct Fixture {
    target: Arc<Mutex<Agent>>,
    target_queue: jcode_agent_runtime::SoftInterruptQueue,
}

/// Send `message` as a wake DM from a coordinator to a worker whose agent is
/// held by `busy` for the whole call, the way a running turn holds it.
async fn wake_busy_worker(message: String) -> (Fixture, tokio::sync::OwnedMutexGuard<Agent>) {
    let sender = test_agent().await;
    let target = test_agent().await;
    let sender_id = sender.lock().await.session_id().to_string();
    let target_id = target.lock().await.session_id().to_string();
    let target_queue = target.lock().await.soft_interrupt_queue();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::from([
            (sender_id.clone(), sender.clone()),
            (target_id.clone(), target.clone()),
        ]),
    ));
    let soft_interrupt_queues: SessionInterruptQueues = Arc::new(RwLock::new(HashMap::new()));
    crate::server::register_session_interrupt_queue(
        &soft_interrupt_queues,
        &target_id,
        target_queue.clone(),
    )
    .await;
    let swarm_members = Arc::new(RwLock::new(HashMap::from([
        (
            sender_id.clone(),
            member(&sender_id, "falcon", "coordinator"),
        ),
        (target_id.clone(), member(&target_id, "bear", "agent")),
    ])));
    let swarms_by_id = Arc::new(RwLock::new(HashMap::from([(
        "swarm-test".to_string(),
        HashSet::from([sender_id.clone(), target_id.clone()]),
    )])));
    let (client_event_tx, mut client_event_rx) = mpsc::unbounded_channel();
    let busy = Arc::clone(&target).lock_owned().await;

    tokio::time::timeout(
        Duration::from_secs(5),
        handle_comm_message(
            1,
            sender_id,
            message,
            Some(target_id),
            None,
            Some(CommDeliveryMode::Wake),
            None,
            None,
            None,
            false,
            &client_event_tx,
            &sessions,
            &soft_interrupt_queues,
            &swarm_members,
            &swarms_by_id,
            &Arc::new(RwLock::new(HashMap::new())),
            &Arc::new(RwLock::new(std::collections::VecDeque::new())),
            &Arc::new(AtomicU64::new(0)),
            &broadcast::channel(16).0,
            &Arc::new(RwLock::new(HashMap::new())),
        ),
    )
    .await
    .expect("comm message should not deadlock");
    match client_event_rx.recv().await.expect("send result") {
        ServerEvent::Done { id } => assert_eq!(id, 1),
        other => panic!("unexpected client event: {other:?}"),
    }
    (
        Fixture {
            target,
            target_queue,
        },
        busy,
    )
}

#[tokio::test]
async fn image_wake_to_a_running_worker_waits_for_its_next_safe_point() {
    let _env = crate::storage::lock_test_env();
    let home = ImageHome::new();
    let (fixture, _busy) = wake_busy_worker(format!("see [#{}]", home.image_id)).await;

    let pending = fixture.target_queue.lock().expect("queue").clone();
    assert_eq!(
        pending.len(),
        1,
        "the running worker's next safe point must see the DM"
    );
    assert_eq!(pending[0].source, SoftInterruptSource::SwarmImages);
    assert_eq!(
        home.deferred_wakes(),
        0,
        "nothing may wait for the turn to end"
    );
}

/// Poll until the worker holds `images` image messages and an empty queue,
/// then make sure nothing delivers the DM a second time.
async fn assert_delivered_once(fixture: &Fixture) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (images, queued) = {
            let agent = fixture.target.lock().await;
            (image_messages(&agent), agent.soft_interrupt_count())
        };
        if images == 1 && queued == 0 {
            break;
        }
        assert!(
            images <= 1 && Instant::now() < deadline,
            "images={images} queued={queued}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let agent = fixture.target.lock().await;
    assert_eq!(image_messages(&agent), 1, "the DM was delivered twice");
    assert_eq!(agent.soft_interrupt_count(), 0);
}

#[tokio::test]
async fn image_wake_injected_mid_turn_is_not_delivered_again_when_the_turn_closes() {
    let _env = crate::storage::lock_test_env();
    let home = ImageHome::new();
    let (fixture, mut busy) = wake_busy_worker(format!("see [#{}]", home.image_id)).await;

    assert_eq!(busy.inject_soft_interrupts_at_safe_point(), 1);
    assert_eq!(image_messages(&busy), 1);
    drop(busy);

    assert_delivered_once(&fixture).await;
}

#[tokio::test]
async fn image_wake_gets_its_own_turn_when_the_running_turn_closes_first() {
    let _env = crate::storage::lock_test_env();
    let home = ImageHome::new();
    let (fixture, busy) = wake_busy_worker(format!("see [#{}]", home.image_id)).await;

    // The turn ends without reaching another safe point.
    drop(busy);

    assert_delivered_once(&fixture).await;
    let agent = fixture.target.lock().await;
    let delivered = agent
        .iter_messages()
        .find(|message| {
            message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Image { .. }))
        })
        .expect("delivered DM");
    assert_eq!(
        delivered.display_role,
        Some(crate::session::StoredDisplayRole::Swarm)
    );
}

#[tokio::test]
async fn image_wake_remains_durable_until_the_previous_turn_releases_its_lease() {
    let _env = crate::storage::lock_test_env();
    let home = ImageHome::new();
    let (fixture, busy) = wake_busy_worker(format!("see [#{}]", home.image_id)).await;
    let session_id = busy.session_id().to_owned();
    let previous = busy.claim_server_turn().expect("previous turn lease");

    // The producer releases the agent before the event publisher drains.
    drop(busy);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let durable_pending = crate::soft_interrupt_store::load(&session_id).unwrap();

    drop(previous);
    assert_delivered_once(&fixture).await;
    assert_eq!(
        durable_pending.len(),
        1,
        "a wake must survive on disk while it cannot claim the turn"
    );
    assert!(
        crate::soft_interrupt_store::load(&session_id)
            .unwrap()
            .is_empty()
    );
}
