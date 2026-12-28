use super::*;

#[tokio::test]
async fn nested_receipt_loss_is_known_before_draining_a_pending_sibling() {
    use crate::tool::{FOREGROUND_RECEIPTS, batch::BatchTool, remote_exec::UnknownToolOutcome};
    use tokio::sync::Notify;
    struct Probe {
        started: Notify,
        finish: Notify,
    }
    #[async_trait::async_trait]
    impl Tool for Probe {
        fn name(&self) -> &str {
            "probe"
        }
        fn description(&self) -> &str {
            "Hold one call while another loses its receipt"
        }
        fn parameters_schema(&self) -> Value {
            json!({"type":"object"})
        }
        async fn execute(&self, input: Value, _: ToolContext) -> Result<ToolOutput> {
            if input["hold"] == true {
                self.started.notify_one();
                self.finish.notified().await;
                Ok(ToolOutput::new("received"))
            } else {
                self.started.notified().await;
                Err(UnknownToolOutcome::new("lost").into())
            }
        }
    }
    let registry = registry().await;
    registry
        .register(
            "batch".into(),
            Arc::new(BatchTool::new(registry.downgrade())),
        )
        .await;
    for (name, input) in [
        (
            "batch",
            json!({"tool_calls":[{"tool":"probe","hold":true},{"tool":"probe"}]}),
        ),
        (
            "codemode",
            json!({"code":"return await Promise.all([tools.probe({hold:true}), tools.probe({})]);"}),
        ),
    ] {
        let probe = Arc::new(Probe {
            started: Notify::new(),
            finish: Notify::new(),
        });
        registry.register("probe".into(), probe.clone()).await;
        let lost = Arc::new(Notify::new());
        let observed = lost.clone();
        let mut call = std::pin::pin!(FOREGROUND_RECEIPTS.scope(
            Some(Arc::new(move |error| {
                assert!(error.is::<UnknownToolOutcome>());
                observed.notify_one();
            })),
            registry.execute(name, input, ctx("nested-receipts"))
        ));
        tokio::select! {
            _ = lost.notified() => (),
            _ = &mut call => panic!("{name} abandoned the sibling"),
            _ = tokio::time::sleep(Duration::from_secs(3)) => panic!("{name} hid the lost receipt"),
        }
        probe.finish.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(3), call)
            .await
            .unwrap();
        assert!(result.unwrap_err().is::<UnknownToolOutcome>());
    }
}

#[tokio::test]
async fn compound_caught_host_panic_closes_admission_before_the_next_call() {
    let registry = registry().await;
    let counter = Arc::new(JsonTool::default());
    registry.register("lookup".into(), counter.clone()).await;
    let error = registry
        .execute(
            "codemode",
            json!({"code": r#"
                try { await tools.lookup({panic:true}); } catch (_) {}
                try { await tools.lookup({id:2}); } catch (_) {}
                return 'done';
            "#}),
            ctx("codemode-caught-panic"),
        )
        .await
        .unwrap_err();
    assert!(error.is::<crate::tool::remote_exec::UnknownToolOutcome>());
    assert_eq!(counter.0.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn compound_env_waits_share_one_deadline_without_changing_standalone_defaults() -> Result<()>
{
    let registry = registry().await;
    let session = "codemode-env-budget";
    registry
        .register("env".into(), Arc::new(crate::tool::env::EnvTool::new()))
        .await;
    let start = tokio::time::Instant::now();
    let report = registry
        .execute(
            "codemode",
            json!({"code": r#"
                const wait = {action:'wait', name:'missing', intent:'wait for test device'};
                return [await tools.env({...wait, timeout_seconds:230}),
                        await tools.env(wait),
                        await tools.env({...wait, timeout_seconds:3600}),
                        await tools.env(wait)];
            "#}),
            ctx(session),
        )
        .await?;
    assert!(report.output.contains("Timed out after 230s"), "{report:?}");
    assert!(
        (1780..1790).contains(&start.elapsed().as_secs()),
        "{report:?}"
    );
    assert!(report.output.contains("Timed out after 0s"), "{report:?}");
    let standalone = registry
        .execute(
            "env",
            json!({"action":"wait", "name":"missing", "intent":"wait for test device"}),
            ctx(session),
        )
        .await?;
    assert!(standalone.output.contains("Timed out after 600s"));
    Ok(())
}

mod bash_budget {
    use super::*;
    use crate::tool::{bash, remote_exec};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
    use tokio::time::{advance, timeout};

    type Peer = BufReader<DuplexStream>;

    async fn attach(session: &str, probes: bool) -> Peer {
        let (client, device) = tokio::io::duplex(8192);
        let (read, write) = tokio::io::split(client);
        let _closed = remote_exec::attach_gateway_worker_stream(
            session,
            Some("device".into()),
            None,
            read,
            write,
            None,
            jcode_serverless::gateway::WorkerCapabilities {
                probe: probes,
                bash_terminal: true,
            },
        )
        .await;
        BufReader::new(device)
    }

    async fn next(peer: &mut Peer) -> Result<Value> {
        let mut line = String::new();
        timeout(Duration::from_secs(5), peer.read_line(&mut line)).await??;
        Ok(serde_json::from_str(&line)?)
    }

    async fn reply(peer: &mut Peer, call: &Value, output: &str) -> Result<()> {
        let result =
            json!({"type":"result", "id":call["id"], "output":output, "metadata":{"exit_code":0}});
        peer.get_mut()
            .write_all(format!("{result}\n").as_bytes())
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn script_admits_default_bash_but_rejects_oversized_calls_before_dispatch() -> Result<()>
    {
        let session = "codemode::bash-budget";
        let registry = registry().await;
        registry
            .register(
                "codemode".into(),
                Arc::new(CodemodeTool {
                    registry: registry.downgrade(),
                    execution_limit: Duration::from_secs(300),
                }),
            )
            .await;
        registry
            .register("bash".into(), Arc::new(bash::BashTool::new()))
            .await;
        let mut peer = attach(session, false).await;

        let code = r#"
            const results = [await tools.bash({command:'default'})];
            for (const timeout of [230000, 600000]) {
                try { await tools.bash({command:'never', timeout}); }
                catch (error) { results.push(error.message); }
            }
            results.push(await tools.bash({command:'short', timeout:1000}));
            return results;
        "#;
        let (report, ()) = timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                registry.execute("codemode", json!({"code":code}), ctx(session)),
                async {
                    for command in ["default", "short"] {
                        let call = next(&mut peer).await?;
                        assert_eq!(call["type"], "call");
                        assert_eq!(call["input"]["command"], command);
                        assert_eq!(call["input"]["timeout"], 600_000);
                        assert_eq!(call["input"]["run_in_background"], false);
                        assert_eq!(call["bash_terminal_v1"], 3_600_000);
                        reply(&mut peer, &call, "received").await?;
                    }
                    Ok::<_, anyhow::Error>(())
                }
            )
        })
        .await??;
        remote_exec::unregister_session_worker(session).await;
        assert_eq!(report.output.matches(BASH_NOT_RUN).count(), 2, "{report:?}");
        assert_eq!(report.output.matches("received").count(), 2);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn slow_probe_consumes_admission_time_without_dispatching_bash() -> Result<()> {
        let session = "codemode::bash-probe";
        let mut peer = attach(session, true).await;
        advance(Duration::from_secs(6)).await; // force an idle-worker probe
        let start = Instant::now();
        let context = ctx(session);
        let input = json!({"command":"never", "timeout":null});

        let (result, frames) = tokio::join!(
            WAIT_DEADLINE.scope(
                start + Duration::from_secs(182),
                remote_exec::execute("bash", input, &context)
            ),
            async {
                let probe = next(&mut peer).await?;
                assert_eq!(probe["type"], "probe_env");
                let cancel = next(&mut peer).await?;
                assert_eq!(cancel["type"], "cancel");
                assert_eq!(cancel["id"], probe["id"]);
                Ok::<_, anyhow::Error>(())
            }
        );
        frames?;
        assert!(start.elapsed() < Duration::from_secs(3));
        let error = result.unwrap_err();
        assert_eq!(error.to_string(), BASH_NOT_RUN);
        assert!(!error.is::<remote_exec::UnknownToolOutcome>());
        remote_exec::unregister_session_worker(session).await;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn elapsed_script_time_limits_admission_not_an_accepted_receipt() -> Result<()> {
        let session = "codemode::bash-elapsed";
        let mut peer = attach(session, false).await;
        let context = ctx(session);
        let deadline = Instant::now() + Duration::from_secs(285);
        advance(Duration::from_secs(223)).await;

        let error = WAIT_DEADLINE
            .scope(
                deadline,
                remote_exec::execute("bash", json!({"command":"never"}), &context),
            )
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), BASH_NOT_RUN);
        let input = json!({"command":"short", "timeout":1000});
        let mut work = std::pin::pin!(
            WAIT_DEADLINE.scope(deadline, remote_exec::execute("bash", input, &context))
        );
        let call = tokio::select! {
            result = &mut work => panic!("missing dispatch: {result:?}"),
            frame = next(&mut peer) => frame?,
        };
        assert_eq!(call["input"]["command"], "short");
        assert_eq!(call["input"]["timeout"], 600_000);
        assert_eq!(call["bash_terminal_v1"], 3_600_000);
        advance(Duration::from_secs(3)).await;
        tokio::time::resume();
        let metadata = timeout(Duration::from_secs(3), work)
            .await??
            .metadata
            .unwrap();
        assert_eq!(metadata["foreground_timeout_ms"], 1000);
        let id = metadata["task_id"].as_str().unwrap();
        reply(&mut peer, &call, "original receipt").await?;
        let manager = crate::background::global();
        let task = manager
            .wait(id, Duration::from_secs(3), false)
            .await
            .unwrap()
            .task;
        assert_eq!(task.exit_code, Some(0));
        assert_eq!(
            manager.output(id).await.as_deref(),
            Some("original receipt")
        );
        std::fs::remove_file(manager.status_path_for(id))?;
        std::fs::remove_file(manager.output_path_for(id))?;
        remote_exec::unregister_session_worker(session).await;
        Ok(())
    }

    #[tokio::test]
    async fn script_handoff_survives_a_catch_without_starting_dependent_work() -> Result<()> {
        let session = "codemode::bash-handoff";
        let registry = registry().await;
        registry
            .register("bash".into(), Arc::new(bash::BashTool::new()))
            .await;
        let mut peer = attach(session, false).await;
        let code = r#"
            try { await tools.bash({command:'once', timeout:30}); }
            catch (_) { try { await tools.bash({command:'never', timeout:30}); } catch (_) {} }
            return 'false success';
        "#;
        let (report, request) = timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                registry.execute("codemode", json!({"code":code}), ctx(session)),
                async {
                    let request = next(&mut peer).await?;
                    assert_eq!(request["input"]["command"], "once");
                    assert_eq!(request["input"]["timeout"], 600_000);
                    assert_eq!(request["bash_terminal_v1"], 3_600_000);
                    Ok::<_, anyhow::Error>(request)
                }
            )
        })
        .await??;
        assert!(!report.output.contains("false success"));
        assert!(report.output.contains("do not rerun"), "{report:?}");
        let id = report
            .output
            .split_once("Task ID: ")
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap();
        let manager = crate::background::global();
        assert!(manager.owned_by(session, id).await);
        assert_eq!(manager.list_owned(session).await.len(), 1);
        let result = json!({"type":"result", "id":request["id"], "output":"original",
            "metadata":{"exit_code":7}});
        peer.get_mut()
            .write_all(format!("{result}\n").as_bytes())
            .await?;
        let task = manager
            .wait(id, Duration::from_secs(3), false)
            .await
            .unwrap()
            .task;
        assert_eq!(task.exit_code, Some(7));
        assert_eq!(manager.output(id).await.as_deref(), Some("original"));
        assert!(!task.outcome_unknown());
        remote_exec::unregister_session_worker(session).await;
        std::fs::remove_file(manager.status_path_for(id))?;
        std::fs::remove_file(manager.output_path_for(id))?;
        Ok(())
    }

    #[tokio::test]
    async fn script_preserves_task_ids_but_stops_if_a_parallel_receipt_is_lost() -> Result<()> {
        check_mixed_receipt("codemode::bash-partial", false).await
    }

    #[tokio::test]
    async fn batch_keeps_script_handoffs_in_the_failed_receipt_only() -> Result<()> {
        check_mixed_receipt("codemode::batched-bash-partial", true).await
    }

    async fn check_mixed_receipt(session: &str, batched: bool) -> Result<()> {
        let registry = registry().await;
        registry
            .register("bash".into(), Arc::new(bash::BashTool::new()))
            .await;
        let mut peer = attach(session, false).await;
        let code = r#"return await Promise.all([
            tools.bash({command:'one', timeout:150}),
            tools.bash({command:'two', timeout:150}),
            tools.bash({command:'lost', timeout:5000})
        ])"#;
        let (tool, input) = if batched {
            registry
                .register(
                    "batch".into(),
                    Arc::new(crate::tool::batch::BatchTool::new(registry.downgrade())),
                )
                .await;
            (
                "batch",
                json!({"tool_calls":[{"tool":"functions.codemode", "code":code}]}),
            )
        } else {
            ("codemode", json!({"code":code}))
        };
        let manager = crate::background::global();
        let mut script = std::pin::pin!(registry.execute(tool, input, ctx(session)));
        let (ids, lost) = tokio::select! {
            result = &mut script => panic!("script didn't drain: {result:?}"),
            calls = timeout(Duration::from_secs(3), async {
                let calls = [next(&mut peer).await?, next(&mut peer).await?, next(&mut peer).await?];
                let lost = calls.iter().find(|c| c["input"]["command"] == "lost").unwrap();
                loop {
                    let tasks = manager.list_owned(session).await;
                    if tasks.len() == 2 { break Ok::<_, anyhow::Error>((tasks, lost["id"].clone())); }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }) => calls??,
        };

        let result = json!({"type":"result", "id":lost, "output":"not an exit"});
        peer.get_mut()
            .write_all(format!("{result}\n").as_bytes())
            .await?;
        let mut error = timeout(Duration::from_secs(3), script).await?.unwrap_err();
        assert!(error.is::<remote_exec::UnknownToolOutcome>());
        let diagnostic = format!("{error:#} {error:?}");
        let (receipt, blocks) = crate::agent::tool_error_result(tool, &mut error);
        assert!(matches!(
            &blocks[0],
            crate::message::ContentBlock::ToolResult { content, is_error: Some(true), .. }
                if content == &receipt
        ));
        assert!(!receipt.contains("not an exit"));
        assert_eq!(receipt.matches("Task ID:").count(), 2);
        assert!(receipt.contains("do not rerun"));
        for task in ids {
            let id = task.task_id;
            assert_eq!(receipt.matches(&id).count(), 1);
            assert!(!diagnostic.contains(&id));
            assert!(manager.cancel(&id).await?);
            std::fs::remove_file(manager.status_path_for(&id))?;
            std::fs::remove_file(manager.output_path_for(&id))?;
        }
        remote_exec::unregister_session_worker(session).await;
        Ok(())
    }

    #[tokio::test]
    async fn explicit_script_background_bash_keeps_the_worker_terminal_budget() -> Result<()> {
        let session = "codemode::bash-background-budget";
        let mut peer = attach(session, false).await;
        let manager = crate::background::global();
        let input = json!({"command":"long", "timeout":1_800_000, "run_in_background":true});
        let admitted = timeout(
            Duration::from_secs(5),
            WAIT_DEADLINE.scope(
                Instant::now() + Duration::from_secs(10),
                remote_exec::execute("bash", input, &ctx(session)),
            ),
        )
        .await??;
        let metadata = admitted.metadata.unwrap();
        let id = metadata["task_id"].as_str().unwrap();
        assert!(manager.owned_by(session, id).await);
        let call = next(&mut peer).await?;
        let reply = json!({"type":"result", "id":call["id"], "output":"done",
            "metadata":{"exit_code":0}});
        peer.get_mut()
            .write_all(format!("{reply}\n").as_bytes())
            .await?;
        let saved = manager
            .wait(id, Duration::from_secs(5), false)
            .await
            .unwrap()
            .task;
        remote_exec::unregister_session_worker(session).await;
        let _ = std::fs::remove_file(manager.status_path_for(id));
        let _ = std::fs::remove_file(manager.output_path_for(id));
        assert_eq!(call["bash_terminal_v1"], 1_800_000);
        assert_eq!(call["input"]["run_in_background"], false);
        assert_eq!(saved.exit_code, Some(0));
        assert!(!saved.outcome_unknown());
        Ok(())
    }

    #[tokio::test]
    async fn local_bash_has_no_wire_cost_and_other_dispatches_keep_their_policy() -> Result<()> {
        assert_eq!(bash::foreground_timeout_ms(Some(u64::MAX)), 600_000);
        let local = bash::BashTool::new();
        let deadline = Instant::now() + Duration::from_secs(125);
        let run =
            |input| WAIT_DEADLINE.scope(deadline, local.execute(input, ctx("codemode-local-bash")));
        let output = run(json!({"command":"echo local"})).await?;
        assert!(output.output.contains("local"));
        let error = run(json!({"command":"echo never", "timeout":u64::MAX}))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), BASH_NOT_RUN);

        let context = ctx("codemode::bash-offline");
        let dispatch = |name, input| remote_exec::execute(name, input, &context);
        let ordinary = dispatch("bash", json!({"command":"test", "timeout":u64::MAX}))
            .await
            .unwrap_err();
        assert!(ordinary.to_string().contains("was not run"));
        for (name, input) in [
            (
                "bash",
                json!({"command":"test", "timeout":600000, "run_in_background":true}),
            ),
            ("read", json!({"file_path":"test"})),
        ] {
            let error = WAIT_DEADLINE
                .scope(Instant::now(), dispatch(name, input))
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), ordinary.to_string());
        }
        Ok(())
    }
}
