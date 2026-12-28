use super::*;

#[test]
fn reload_wait_fallback_explains_underlying_work() {
    for (name, action, expected) in [
        ("bg", "wait", "reload grace period"),
        ("swarm", "await_members", "agents may still be running"),
    ] {
        let call = ToolCall {
            id: "reload-wait".into(),
            name: name.into(),
            input: serde_json::json!({ "action": action }),
            intent: None,
            thought_signature: None,
        };
        let (message, is_error) = reload_interrupted_tool_result(&call, 1.2);
        assert!(!is_error);
        assert!(message.contains(expected), "{message}");
        assert!(message.contains(action), "{message}");
        assert!(message.contains("Rerun the same tool call"), "{message}");
    }
}

#[tokio::test]
async fn backgrounded_codemode_receipts_survive_session_reload() {
    use crate::bus::{Bus, BusEvent};
    use crate::message::{ContentBlock, Role};
    use crate::session::{Session, render_messages};

    let mut session = Session::create(None, None);
    let session_id = session.id().to_owned();
    let call_id = "backgrounded-code";
    let mut events = Bus::global().subscribe();
    let (finish, release) = tokio::sync::oneshot::channel();
    let work = tokio::spawn(async move {
        release.await.unwrap();
        let output = ToolOutput::new("the actual report").with_metadata(serde_json::json!({
            "codemode": {
                "codemode_status": "success",
                "codemode_calls": [{"tool": "read", "status": "success", "duration_ms": 8}],
                "report_body_bytes": 17
            }
        }));
        assert!(crate::tool::codemode_ledger::output_summary("codemode", &output).is_some());
        Ok(output)
    });

    let handoff = wait_for_started_tool(
        "codemode".into(),
        None,
        ToolContext {
            session_id: session_id.clone(),
            message_id: "test".into(),
            tool_call_id: call_id.into(),
            working_dir: None,
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: ToolExecutionMode::AgentTurn,
        },
        Some(Duration::from_millis(10)),
        None,
        work,
    )
    .await
    .unwrap();
    assert!(handoff.output.contains("moved to background"));
    let displayed_handoff = handoff.output.replace(
        crate::tool::BACKGROUND_WAIT_GUIDANCE,
        "(Same background-task guidance as above.)",
    );
    assert_ne!(displayed_handoff, handoff.output);
    session.add_message(
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: call_id.into(),
            name: "codemode".into(),
            input: serde_json::json!({"code": "await tools.read({})"}),
            thought_signature: None,
        }],
    );
    session.add_message(
        Role::User,
        vec![ContentBlock::ToolResult {
            tool_use_id: call_id.into(),
            content: displayed_handoff.clone(),
            is_error: None,
        }],
    );
    session.save().unwrap();
    drop(session);
    finish.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let BusEvent::BackgroundTaskCompleted(event) = events.recv().await.unwrap()
                && event.session_id == session_id
            {
                break;
            }
        }
    })
    .await
    .expect("the adopted task should finish");

    let reloaded = Session::load(&session_id).unwrap();
    let rows = render_messages(&reloaded);
    let row = rows.iter().find(|row| row.role == "tool").unwrap();
    assert_eq!(row.content, displayed_handoff);
    let receipts = row
        .codemode
        .as_ref()
        .expect("the history row retains receipts");
    assert_eq!(receipts.calls.len(), 1);
    assert_eq!(receipts.calls[0].tool, "read");
    assert_eq!(
        receipts.report_body_bytes, None,
        "the row holds the handoff, not the report"
    );

    let mut child = Session::create(Some(session_id), None);
    child.inherit_messages(&reloaded).unwrap();
    child.save().unwrap();
    let child = Session::load(child.id()).unwrap();
    let child_rows = render_messages(&child);
    let inherited = child_rows.iter().find(|row| row.role == "tool").unwrap();
    assert_eq!(inherited.content, row.content);
    assert_eq!(inherited.codemode.as_deref(), Some(receipts.as_ref()));
}

#[tokio::test(start_paused = true)]
async fn configured_streaming_budget_and_disabled_handoff() {
    for budget in [Duration::from_millis(25), Duration::from_secs(12)] {
        let bg = InterruptSignal::new();
        let shutdown = InterruptSignal::new();
        let start = tokio::time::Instant::now();
        assert!(wait_for_tool_handoff(&bg, &shutdown, Some(budget), None).await);
        assert_eq!(start.elapsed(), budget);
    }
    for shutdown_requested in [false, true] {
        let bg = InterruptSignal::new();
        let shutdown = InterruptSignal::new();
        tokio::select! {
            biased;
            _ = wait_for_tool_handoff(&bg, &shutdown, None, None) => {
                panic!("zero budget should disable automatic handoff");
            }
            _ = tokio::time::sleep(Duration::from_secs(30)) => {}
        }
        if shutdown_requested {
            shutdown.fire();
        } else {
            bg.fire();
        }
        assert!(!wait_for_tool_handoff(&bg, &shutdown, None, None).await);
    }
}

#[tokio::test(start_paused = true)]
async fn sdk_dispatch_cannot_be_backgrounded_before_its_receipt() {
    use crate::protocol::{SessionToolConfig, SessionToolDefinition};
    use crate::tool::{remote_exec::UnknownToolOutcome, sdk};
    let session = "callback-receipt-budget";
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    sdk::configure(
        session,
        session,
        SessionToolConfig {
            custom: vec![SessionToolDefinition {
                name: "bg".into(),
                description: "sdk override".into(),
                parameters: serde_json::json!({}),
            }],
            ..Default::default()
        },
        tx,
    )
    .unwrap();
    let registry = Registry::empty();
    assert!(registry.execution_requires_receipt(session, "functions.bg"));
    for tool in ["functions.file_write", "Bash", "batch", "codemode"] {
        assert!(registry.execution_requires_receipt("tenant::child", tool));
    }
    let ctx = ToolContext {
        session_id: session.into(),
        message_id: "message".into(),
        tool_call_id: "sdk-budget".into(),
        working_dir: None,
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: ToolExecutionMode::AgentTurn,
    };
    for action in ["status", "wait"] {
        let work = execute_with_background_budget(
            Registry::empty(),
            "functions.bg".into(),
            serde_json::json!({"action":action}),
            ctx.clone(),
            Duration::from_millis(1),
        );
        tokio::pin!(work);
        let event = tokio::select! {
            result = &mut work => panic!("unexpected early handoff: {result:?}"),
            event = rx.recv() => event.unwrap(),
        };
        let ServerEvent::ToolCall { call_id, .. } = event else {
            panic!()
        };
        crate::incoming_message::notify(session);
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(futures::poll!(&mut work).is_pending());
        if action == "status" {
            sdk::complete(session, session, &call_id, "settled".into(), None).unwrap();
            assert_eq!(work.await.unwrap().output, "settled");
        } else {
            drop(sdk::ConnectionGuard(session.into()));
            assert!(work.await.unwrap_err().is::<UnknownToolOutcome>());
        }
    }
    sdk::remove_session(session);
}

#[tokio::test(start_paused = true)]
async fn callback_paths_honor_custom_and_disabled_budgets() {
    // SDK and nonstreaming calls share execute_with_background_budget.
    for (budget, action, backgrounded) in [
        (Duration::from_millis(1250), "status", true),
        (Duration::from_secs(12), "status", false),
        (Duration::ZERO, "status", false),
        (Duration::from_millis(10), "wait", false),
    ] {
        let registry = Registry::empty();
        registry.register("bg".into(), Arc::new(WaitProbe)).await;
        let ctx = ToolContext {
            session_id: format!("configured-handoff-{action}-{}", budget.as_millis()),
            message_id: "message".into(),
            tool_call_id: "configured-probe".into(),
            working_dir: None,
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: ToolExecutionMode::Direct,
        };
        let start = tokio::time::Instant::now();
        let result = execute_with_background_budget(
            registry,
            "bg".into(),
            serde_json::json!({"action": action, "intent": "Run  parser\ntests"}),
            ctx,
            budget,
        )
        .await
        .unwrap();
        if backgrounded {
            assert_eq!(start.elapsed(), budget);
            assert!(result.output.contains("automatically after 1.25 seconds"));
            assert!(result.output.contains("task_id:"));
            let task_id = result
                .output
                .split("task_id: ")
                .nth(1)
                .unwrap()
                .split(')')
                .next()
                .unwrap();
            let finished = crate::background::global()
                .wait(task_id, Duration::from_secs(30), false)
                .await
                .unwrap();
            assert_eq!(
                finished.task.status,
                crate::bus::BackgroundTaskStatus::Completed
            );
            assert_eq!(
                finished.task.display_name.as_deref(),
                Some("Run parser tests")
            );
            assert_eq!(
                crate::background::global().output(task_id).await.unwrap(),
                "wait finished"
            );
        } else {
            assert_eq!(start.elapsed(), Duration::from_secs(8));
            assert_eq!(result.output, "wait finished");
        }
    }
}

#[cfg(unix)]
async fn check_bash_handoff(explicit: bool, persist: bool) {
    let registry = Registry::empty();
    registry
        .register("bash".into(), Arc::new(crate::tool::TestBashTool::new()))
        .await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext {
        session_id: format!("bash-handoff-{}", uuid::Uuid::new_v4()),
        message_id: "message".into(),
        tool_call_id: "command".into(),
        working_dir: Some(dir.path().to_owned()),
        stdin_request_tx: None,
        graceful_shutdown_signal: persist.then(InterruptSignal::new),
        execution_mode: ToolExecutionMode::AgentTurn,
    };
    // The command outlives both the agent budget and Bash's foreground timeout.
    // An explicit background timeout would be a hard limit, so omit it there.
    let mut input = serde_json::json!({
        "command": "echo once >> launches; sleep 0.35; echo original-output; (exit 7)",
        "intent": "Check a local command",
        "run_in_background": explicit,
        "wake": true,
    });
    if !explicit {
        input["timeout"] = 100.into();
    }
    let result = execute_with_background_budget(
        registry,
        if explicit { "functions.Bash" } else { "bash" }.into(),
        input,
        ctx,
        Duration::from_millis(5),
    )
    .await
    .unwrap();
    let metadata = result.metadata.expect("Bash returned its own task");
    let id = metadata["task_id"].as_str().unwrap();
    let manager = crate::background::global();
    let saved = manager
        .wait(id, Duration::from_secs(10), false)
        .await
        .unwrap()
        .task;
    let output = manager.output(id).await.unwrap();
    let _ = std::fs::remove_file(manager.output_path_for(id));
    let _ = std::fs::remove_file(manager.status_path_for(id));
    assert!(result.output.contains(id));
    assert_eq!(saved.exit_code, Some(7), "{saved:?}: {output}");
    assert!(!saved.outcome_unknown() && saved.wake && saved.notify);
    assert!(output.contains("original-output"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("launches")).unwrap(),
        "once\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn explicit_background_bash_keeps_its_own_task() {
    check_bash_handoff(true, false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn agent_budget_keeps_bash_handoff_past_its_timeout() {
    for persist in [false, true] {
        check_bash_handoff(false, persist).await;
    }
}

#[tokio::test]
async fn dropping_the_waiter_stops_a_tool_that_was_not_handed_off() {
    struct Dropped(Option<tokio::sync::oneshot::Sender<()>>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            let _ = self.0.take().unwrap().send(());
        }
    }
    let (dropped, stopped) = tokio::sync::oneshot::channel();
    let (started, running) = tokio::sync::oneshot::channel();
    let work = tokio::spawn(async move {
        let _dropped = Dropped(Some(dropped));
        started.send(()).unwrap();
        std::future::pending().await
    });
    let ctx = ToolContext {
        session_id: "dropped-waiter".into(),
        message_id: "message".into(),
        tool_call_id: "dropped".into(),
        working_dir: None,
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: ToolExecutionMode::AgentTurn,
    };
    let mut waiter = Box::pin(wait_for_started_tool(
        "read".into(),
        None,
        ctx,
        None,
        None,
        work,
    ));
    running.await.unwrap();
    assert!(futures::poll!(&mut waiter).is_pending());
    drop(waiter);
    tokio::time::timeout(Duration::from_secs(5), stopped)
        .await
        .expect("the abandoned tool must stop")
        .unwrap();
}

struct WaitProbe;

#[cfg(unix)]
#[tokio::test]
async fn bash_handoff_budget_starts_after_slow_pre_tool_hook() {
    use std::os::unix::fs::PermissionsExt;

    const CHILD: &str = "JCODE_TEST_SLOW_PRE_TOOL_DIR";
    let Some(dir) = jcode_env::var_os(CHILD).map(PathBuf::from) else {
        let dir = tempfile::tempdir().unwrap();
        let hook = dir.path().join("pre-tool");
        std::fs::write(&hook, "#!/bin/sh\nsleep 1.5\ntouch hook-finished\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                concat!(
                    module_path!(),
                    "::bash_handoff_budget_starts_after_slow_pre_tool_hook"
                )
                .split_once("::")
                .unwrap()
                .1,
                "--nocapture",
            ])
            .env_clear()
            .envs(jcode_env::vars_os().filter(|(key, _)| key == "PATH"))
            .env("HOME", dir.path())
            .env("JCODE_HOME", dir.path())
            .env("JCODE_TEST_SESSION", "1")
            .env("JCODE_HOOK_PRE_TOOL", hook)
            .env(CHILD, dir.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    };
    let _allow_hooks = jcode_base::hooks::TestHooksGuard::allow();

    let registry = Registry::empty();
    registry
        .register("bash".into(), Arc::new(crate::tool::TestBashTool::new()))
        .await;
    let result = execute_with_background_budget(
        registry,
        "bash".into(),
        serde_json::json!({"command": "test -f hook-finished && echo completed-after-hook"}),
        ToolContext {
            session_id: "slow-pre-tool-bash".into(),
            message_id: "message".into(),
            tool_call_id: "echo-after-hook".into(),
            working_dir: Some(dir),
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: ToolExecutionMode::Direct,
        },
        Duration::from_millis(500),
    )
    .await;

    let output = result.expect("the Bash call should finish after the hook");
    assert_eq!(output.output.trim(), "completed-after-hook");
}

/// A human decision wait is not handed off: the tool runs long past the 3s
/// foreground budget. Hook isolation is not this test's job any more: test builds
/// suppress the machine's hooks by default (jcode-base `hooks_suppressed`), so the
/// paused clock sees only the tool's own wait.
#[tokio::test(start_paused = true)]
async fn ask_waits_past_budget_and_returns_its_answer() {
    let registry = Registry::empty();
    registry.register("ask".into(), Arc::new(WaitProbe)).await;
    let ctx = ToolContext {
        session_id: "foreground-ask-probe".into(),
        message_id: "message".into(),
        tool_call_id: "ask-probe".into(),
        working_dir: None,
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: ToolExecutionMode::Direct,
    };
    let start = tokio::time::Instant::now();
    let result = execute_with_background_budget(
        registry,
        "ask".into(),
        serde_json::json!({"question": "Continue?"}),
        ctx,
        Duration::from_secs(3),
    )
    .await
    .unwrap();
    assert_eq!(start.elapsed(), Duration::from_secs(8));
    assert_eq!(result.output, "wait finished");
}

#[tokio::test(start_paused = true)]
async fn streaming_ask_wait_is_not_automatically_backgrounded() {
    for input in [
        serde_json::json!({}),
        serde_json::json!({"action": "choose"}),
    ] {
        assert!(!auto_background_allowed("ask", &input));
        let bg = InterruptSignal::new();
        let shutdown = InterruptSignal::new();
        tokio::select! {
            biased;
            _ = wait_for_tool_handoff(&bg, &shutdown, handoff_budget("ask", &input, Duration::from_secs(3)), None) => {
                panic!("human decision was automatically backgrounded");
            }
            _ = tokio::time::sleep(Duration::from_secs(30)) => {}
        }
        shutdown.fire();
        assert!(!wait_for_tool_handoff(&bg, &shutdown, None, None).await);
    }
}

#[tokio::test(start_paused = true)]
async fn native_ask_tool_wait_is_not_automatically_backgrounded() {
    // The registered tool is named `ask`; a human cannot answer inside the 3s
    // foreground budget, so handing it off would hide the picker from the turn.
    let input = serde_json::json!({"questions": []});
    assert!(!auto_background_allowed("ask", &input));
    let bg = InterruptSignal::new();
    let shutdown = InterruptSignal::new();
    tokio::select! {
        biased;
        _ = wait_for_tool_handoff(&bg, &shutdown, handoff_budget("ask", &input, Duration::from_secs(3)), None) => {
            panic!("ask was automatically backgrounded");
        }
        _ = tokio::time::sleep(Duration::from_secs(30)) => {}
    }
}

#[tokio::test(start_paused = true)]
async fn applet_owner_wait_stays_foreground_for_forty_minutes_and_can_be_interrupted() {
    let input = serde_json::json!({"express": "root = Text(\"Ready\")", "wait": true});
    let foreground = Duration::from_secs(3);
    let bg = InterruptSignal::new();
    let shutdown = InterruptSignal::new();
    tokio::select! {
        biased;
        _ = wait_for_tool_handoff(&bg, &shutdown, handoff_budget("applet", &input, foreground), None) => {
            panic!("a pending owner action was automatically backgrounded");
        }
        _ = tokio::time::sleep(Duration::from_secs(40 * 60)) => {}
    }
    shutdown.fire();
    assert!(!wait_for_tool_handoff(&bg, &shutdown, None, None).await);
    assert_eq!(
        handoff_budget("applet", &serde_json::json!({"wait": false}), foreground),
        Some(foreground)
    );
    assert_eq!(
        handoff_budget(
            "applet",
            &serde_json::json!({"action": "list", "wait": true}),
            foreground
        ),
        Some(foreground)
    );
}

#[async_trait::async_trait]
impl crate::tool::Tool for WaitProbe {
    fn name(&self) -> &str {
        "bg"
    }
    fn description(&self) -> &str {
        "Wait probe"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type":"object"})
    }
    async fn execute(
        &self,
        _: serde_json::Value,
        _: ToolContext,
    ) -> Result<crate::tool::ToolOutput> {
        tokio::time::sleep(Duration::from_secs(8)).await;
        Ok(crate::tool::ToolOutput::new("wait finished"))
    }
}

#[tokio::test(start_paused = true)]
async fn nonstreaming_background_wait_returns_original_result_after_budget() {
    let registry = Registry::empty();
    registry.register("bg".into(), Arc::new(WaitProbe)).await;
    let ctx = ToolContext {
        session_id: "foreground-wait-probe".into(),
        message_id: "message".into(),
        tool_call_id: "wait-probe".into(),
        working_dir: None,
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: ToolExecutionMode::Direct,
    };
    let start = tokio::time::Instant::now();
    let result = execute_with_background(
        registry,
        "bg".into(),
        serde_json::json!({"action":"wait"}),
        ctx,
    )
    .await
    .unwrap();
    assert_eq!(result.output, "wait finished");
    assert_eq!(start.elapsed(), Duration::from_secs(8));
}

#[tokio::test(start_paused = true)]
async fn background_wait_is_not_automatically_backgrounded() {
    let input = serde_json::json!({"action": "wait", "task_id": "task"});
    assert!(!auto_background_allowed("bg", &input));
    assert!(auto_background_allowed(
        "bg",
        &serde_json::json!({"action": "status"})
    ));
    assert!(auto_background_allowed("bash", &input));
    assert!(!auto_background_allowed(
        "env",
        &serde_json::json!({"action": "wait"})
    ));
    let bg = InterruptSignal::new();
    let shutdown = InterruptSignal::new();
    tokio::select! {
        biased;
        _ = wait_for_tool_handoff(&bg, &shutdown, handoff_budget("bg", &input, Duration::from_secs(3)), None) => {
            panic!("bg wait was backgrounded while waiting for its dependency");
        }
        _ = tokio::time::sleep(Duration::from_secs(30)) => {}
    }
    shutdown.fire();
    assert!(!wait_for_tool_handoff(&bg, &shutdown, None, None).await);
}

#[tokio::test(start_paused = true)]
async fn slow_tool_handoff_occurs_after_three_seconds_without_cancelling_work() {
    let bg = InterruptSignal::new();
    let shutdown = InterruptSignal::new();
    let mut work = tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(10)).await;
        42
    });
    let start = tokio::time::Instant::now();
    tokio::select! {
        biased;
        _ = &mut work => panic!("slow work completed before handoff"),
        automatic = wait_for_tool_handoff(&bg, &shutdown, Some(Duration::from_secs(3)), None) => assert!(automatic),
    }
    assert_eq!(start.elapsed(), Duration::from_secs(3));
    assert!(!work.is_finished());
    assert_eq!(work.await.unwrap(), 42);
}

#[tokio::test(start_paused = true)]
async fn fast_tool_finishes_in_foreground() {
    let bg = InterruptSignal::new();
    let shutdown = InterruptSignal::new();
    tokio::select! {
        biased;
        _ = tokio::time::sleep(Duration::from_secs(1)) => {},
        _ = wait_for_tool_handoff(&bg, &shutdown, Some(Duration::from_secs(3)), None) => panic!("fast tool backgrounded"),
    }
}

#[tokio::test(start_paused = true)]
async fn manual_background_and_shutdown_do_not_wait_for_budget() {
    for shutdown_requested in [false, true] {
        let bg = InterruptSignal::new();
        let shutdown = InterruptSignal::new();
        if shutdown_requested {
            shutdown.fire();
        } else {
            bg.fire();
        }
        let start = tokio::time::Instant::now();
        assert!(!wait_for_tool_handoff(&bg, &shutdown, Some(Duration::from_secs(3)), None).await);
        assert_eq!(start.elapsed(), Duration::ZERO);
    }
}

/// A tool that ignores the turn's cancel signal must not hold the turn open.
/// The incident behind this: a bash `sleep`/poll loop kept the turn at
/// "thinking" for minutes because cancellation never reached the tool wait.
struct IgnoresCancel {
    started: Arc<tokio::sync::Notify>,
}

use crate::tool::ToolOutput;
use async_trait::async_trait;

#[async_trait]
impl crate::tool::Tool for IgnoresCancel {
    fn name(&self) -> &str {
        "ignores_cancel"
    }
    fn description(&self) -> &str {
        "Never finishes on its own during the test"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(&self, _: serde_json::Value, _: ToolContext) -> Result<ToolOutput> {
        self.started.notify_waiters();
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(ToolOutput::new("never"))
    }
}

#[tokio::test]
async fn cancel_ends_a_tool_that_ignores_the_shutdown_signal() {
    let registry = Registry::empty();
    let started = Arc::new(tokio::sync::Notify::new());
    registry
        .register(
            "ignores_cancel".into(),
            Arc::new(IgnoresCancel {
                started: Arc::clone(&started),
            }),
        )
        .await;
    let shutdown = InterruptSignal::new();
    let ctx = ToolContext {
        session_id: "cancel-ignored-tool".into(),
        message_id: "message".into(),
        tool_call_id: "cancel-probe".into(),
        working_dir: None,
        stdin_request_tx: None,
        graceful_shutdown_signal: Some(shutdown.clone()),
        execution_mode: ToolExecutionMode::AgentTurn,
    };
    crate::turn_cancel_registry::mark_interruption(
        &ctx.session_id,
        crate::turn_cancel_registry::TurnInterruptionReason::Cancel,
    );

    let started_at = std::time::Instant::now();
    let fire = tokio::spawn(async move {
        started.notified().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        shutdown.fire();
    });
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        execute_with_background_budget(
            registry,
            "ignores_cancel".into(),
            serde_json::json!({}),
            ctx,
            Duration::from_secs(60),
        ),
    )
    .await
    .expect("a cancel must end the tool wait instead of waiting for the tool");
    fire.await.unwrap();
    assert!(
        started_at.elapsed() < Duration::from_secs(2),
        "cancel must end the tool wait within ~2s, took {:?}",
        started_at.elapsed()
    );
    let output = result
        .expect("an interrupted tool reports instead of hanging")
        .output;
    assert!(
        output.to_lowercase().contains("interrupt") || output.to_lowercase().contains("stopped"),
        "the interrupted tool must say so, got: {output}"
    );
}

#[cfg(not(windows))]
fn pid_is_alive(pid: i32) -> bool {
    jcode_sys::kill(pid, 0).is_ok()
}

/// A bash call that was promoted to a background task still belongs to the
/// turn: cancelling the turn must stop it, not leave the command running.
#[cfg(not(windows))]
#[tokio::test]
async fn cancel_stops_a_bash_call_promoted_to_background() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let registry = Registry::empty();
    registry
        .register("bash".into(), Arc::new(crate::tool::TestBashTool::new()))
        .await;
    let shutdown = InterruptSignal::new();
    let ctx = ToolContext {
        session_id: "promoted-bash-cancel".into(),
        message_id: "message".into(),
        tool_call_id: "promoted-bash".into(),
        working_dir: Some(dir.path().into()),
        stdin_request_tx: None,
        graceful_shutdown_signal: Some(shutdown.clone()),
        execution_mode: ToolExecutionMode::Direct,
    };
    crate::turn_cancel_registry::mark_interruption(
        &ctx.session_id,
        crate::turn_cancel_registry::TurnInterruptionReason::Cancel,
    );

    let command = format!(
        "echo $$ > {}; while :; do sleep 0.1; done",
        pid_file.display()
    );
    let promoted = execute_with_background_budget(
        registry,
        "bash".into(),
        serde_json::json!({ "command": command }),
        ctx,
        Duration::from_millis(150),
    )
    .await
    .expect("the promoted call reports instead of blocking");
    assert!(
        promoted.output.contains("moved to background"),
        "expected a background handoff, got: {}",
        promoted.output
    );

    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid_is_alive(pid), "the promoted command must be running");

    shutdown.fire();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while pid_is_alive(pid) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        !pid_is_alive(pid),
        "cancelling the turn must kill a promoted bash command, pid {pid} is still alive"
    );
}

/// 2026-11-18: a `bg wait` held the coordinator's turn while the daemon died;
/// nothing ever returned control. No tool call may block a turn past the
/// 15-minute ceiling, including waits that are never auto-backgrounded and a
/// configuration that disables the handoff. A human decision is the only
/// exemption.
#[test]
fn every_non_human_call_has_a_fifteen_minute_ceiling() {
    let ceiling = Duration::from_secs(15 * 60);
    let wait = serde_json::json!({"action": "wait", "task_id": "t"});
    let status = serde_json::json!({"action": "status"});
    assert_eq!(MAX_BLOCKING_TOOL_WAIT, ceiling);
    assert_eq!(
        tool_handoff::handoff_budget("bg", &wait, Duration::from_secs(3)),
        Some(ceiling),
        "a bg wait must still end at the ceiling"
    );
    assert_eq!(
        tool_handoff::handoff_budget("bash", &status, Duration::ZERO),
        Some(ceiling),
        "a disabled foreground budget must not mean an unbounded wait"
    );
    assert_eq!(
        tool_handoff::handoff_budget("bash", &status, Duration::from_secs(3600)),
        Some(ceiling),
        "an oversized foreground budget is clamped"
    );
    assert_eq!(
        tool_handoff::handoff_budget("bash", &status, Duration::from_secs(3)),
        Some(Duration::from_secs(3))
    );
    assert_eq!(
        tool_handoff::handoff_budget("ask", &serde_json::json!({}), Duration::from_secs(3)),
        None
    );
}

/// A call that is never auto-backgrounded still returns control at the
/// ceiling: the work keeps running in the background and the turn goes on.
#[tokio::test(start_paused = true)]
async fn a_never_backgrounded_wait_releases_the_turn_at_the_ceiling() {
    struct Forever;
    #[async_trait]
    impl crate::tool::Tool for Forever {
        fn name(&self) -> &str {
            "bg"
        }
        fn description(&self) -> &str {
            "waits far longer than any turn may block"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, _: serde_json::Value, _: ToolContext) -> Result<ToolOutput> {
            tokio::time::sleep(Duration::from_secs(10 * 3600)).await;
            Ok(ToolOutput::new("never"))
        }
    }
    let registry = Registry::empty();
    registry.register("bg".into(), Arc::new(Forever)).await;
    let ctx = ToolContext {
        session_id: "ceiling-probe".into(),
        message_id: "message".into(),
        tool_call_id: "ceiling".into(),
        working_dir: None,
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: ToolExecutionMode::Direct,
    };
    let start = tokio::time::Instant::now();
    let result = execute_with_background_budget(
        registry,
        "bg".into(),
        serde_json::json!({"action": "wait", "task_id": "t"}),
        ctx,
        Duration::from_secs(3),
    )
    .await
    .unwrap();
    assert_eq!(start.elapsed(), Duration::from_secs(15 * 60));
    assert!(
        result.output.contains("moved to background"),
        "{}",
        result.output
    );
}
