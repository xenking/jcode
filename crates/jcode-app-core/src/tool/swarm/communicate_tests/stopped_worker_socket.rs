#[tokio::test]
async fn explicitly_resume_stopped_worker_with_its_old_client_still_connected() -> Result<()> {
    let _env_lock = crate::storage::lock_test_env();
    let runtime = tempfile::TempDir::new()?;
    let socket = runtime.path().join("jcode.sock");
    let debug_socket = runtime.path().join("debug.sock");
    let _home = EnvGuard::set("JCODE_HOME", runtime.path());
    let _runtime = EnvGuard::set("JCODE_RUNTIME_DIR", runtime.path());
    let _tmp = EnvGuard::set("TMPDIR", runtime.path());
    let _socket = EnvGuard::set("JCODE_SOCKET", &socket);
    let _test = EnvGuard::set("JCODE_TEST_SESSION", "1");
    let _debug = EnvGuard::set("JCODE_DEBUG_CONTROL", "1");
    let _swarm = EnvGuard::set("JCODE_SWARM_ID", "stop-open-worker");
    let provider = Arc::new(DelayedTestProvider {
        delay: Duration::ZERO,
    });
    let server = Server::new_with_paths(provider, socket.clone(), debug_socket.clone());
    let mut server_task = tokio::spawn(async move { server.run().await });
    wait_for_server_socket(&socket, &mut server_task).await?;

    async fn reply(client: &mut RawClient, request: Request) -> Result<ServerEvent> {
        let req_id = client.send_request(request).await?;
        let event = client
            .read_until(Duration::from_secs(5), |event| {
                matches!(event,
                    ServerEvent::Done { id }
                    | ServerEvent::Error { id, .. }
                    | ServerEvent::History { id, .. }
                    | ServerEvent::CommSpawnResponse { id, .. } if *id == req_id)
            })
            .await?;
        if let ServerEvent::Error { message, .. } = event {
            anyhow::bail!("{message}");
        }
        Ok(event)
    }

    async fn spawned_runtime_count(socket: &Path) -> Result<u64> {
        let mut debug = RawClient::connect(socket).await?;
        debug
            .send_request(Request::DebugCommand {
                id: 103,
                command: "server:info".into(),
                session_id: None,
            })
            .await?;
        let ServerEvent::DebugResponse {
            ok: true, output, ..
        } = debug.read_event().await?
        else {
            anyhow::bail!("could not read server:info");
        };
        serde_json::from_str::<serde_json::Value>(&output)?["spawned_swarm_agent_count"]
            .as_u64()
            .ok_or_else(|| anyhow::anyhow!("server:info did not report spawned runtime count"))
    }

    let mut owner = RawClient::connect(&socket).await?;
    owner.subscribe(runtime.path()).await?;
    let owner_id = owner.session_id().await?;
    let spawn = reply(
        &mut owner,
        serde_json::from_value(json!({
            "type": "comm_spawn", "id": 100, "session_id": owner_id,
            "spawn_mode": "headless", "isolation": "shared"
        }))?,
    )
    .await?;
    let ServerEvent::CommSpawnResponse { new_session_id, .. } = spawn else {
        anyhow::bail!("unexpected spawn response: {spawn:?}");
    };
    let resume = |client: &str| Request::ResumeSession {
        id: 101,
        session_id: new_session_id.clone(),
        client_instance_id: Some(client.into()),
        client_has_local_history: false,
        allow_session_takeover: false,
        client_name: None,
    };
    let mut old_window = RawClient::connect(&socket).await?;
    old_window.subscribe(runtime.path()).await?;
    reply(&mut old_window, resume("old-window")).await?;
    assert_eq!(old_window.session_id().await?, new_session_id);
    let prompt = "worker history before Stop";
    let turn_id = old_window.send_message(prompt).await?;
    old_window.wait_for_done(turn_id).await?;

    reply(
        &mut owner,
        Request::CommStop {
            id: 102,
            session_id: owner_id.clone(),
            target_session: new_session_id.clone(),
            force: None,
        },
    )
    .await?;
    old_window
        .read_until(Duration::from_secs(5), |event| {
            matches!(event, ServerEvent::SessionCloseRequested { .. })
        })
        .await?;
    let mut new_window = RawClient::connect(&socket).await?;
    new_window.subscribe(runtime.path()).await?;
    let ServerEvent::History {
        session_id,
        messages,
        ..
    } = reply(&mut new_window, resume("new-window")).await?
    else {
        anyhow::bail!("resume did not return history");
    };
    assert_eq!(session_id, new_session_id);
    assert!(
        messages
            .iter()
            .any(|row| row.role == "user" && row.content == prompt)
    );
    assert_eq!(new_window.session_id().await?, new_session_id);
    assert_eq!(old_window.session_id().await?, new_session_id);
    assert_eq!(
        owner
            .comm_status(&owner_id, &new_session_id)
            .await?
            .status
            .as_deref(),
        Some("stopped")
    );
    assert!(crate::turn_activity::session_is_stopped(&new_session_id));
    assert_eq!(spawned_runtime_count(&debug_socket).await?, 1);

    drop(old_window);
    drop(new_window);
    tokio::time::timeout(Duration::from_secs(5), async {
        while spawned_runtime_count(&debug_socket).await? != 0 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    server_task.abort();
    Ok(())
}
