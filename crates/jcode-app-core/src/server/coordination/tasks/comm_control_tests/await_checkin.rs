#[tokio::test(start_paused = true)]
async fn pending_background_await_registers_once_and_completion_clears_it() {
    let (_env, _runtime_dir) = RuntimeEnvGuard::new();
    let requester = "req-checkin";
    let swarm = "swarm-checkin";
    let state = pending_background_await(requester, swarm);
    let members = Arc::new(RwLock::new(HashMap::from([
        (requester.to_string(), member(requester, swarm, "ready")),
        (
            "worker-checkin".to_string(),
            member("worker-checkin", swarm, "running"),
        ),
    ])));
    let swarms = Arc::new(RwLock::new(HashMap::from([(
        swarm.to_string(),
        HashSet::from([requester.to_string(), "worker-checkin".to_string()]),
    )])));
    let (events, _rx) = broadcast::channel(32);
    let rt = AwaitMembersRuntime::default();
    let mut bus = crate::bus::Bus::global().subscribe();
    crate::server::comm_await::spawn_or_resume_await_members(
        state.clone(),
        requester.to_string(),
        &[],
        members,
        swarms,
        events,
        rt.clone(),
    )
    .await;
    let reminders = crate::server::reminders::deadline;
    tokio::time::sleep(Duration::from_millis(1)).await;
    let registered = reminders(requester).expect("watcher registers a durable pending reminder");
    for _ in 0..2 {
        tokio::time::sleep(Duration::from_secs(901)).await;
        assert_eq!(reminders(requester), Some(registered));
        while let Ok(event) = bus.try_recv() {
            assert!(
                !matches!(event, crate::bus::BusEvent::SwarmAwaitCompleted(event) if event.session_id == requester),
                "watchers no longer wake on their own clocks"
            );
        }
    }
    let completed =
        crate::server::comm_await::finish_await(&rt, &state, true, vec![], "Done".into())
            .await
            .expect("completion still emits its own wake");
    assert!(completed.wake && !completed.checkin);
    assert_eq!(reminders(requester), None);
}
