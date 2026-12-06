use super::worker::execute_worker_hook;
use super::*;

#[tokio::test]
async fn hook_input_failure_is_reported_instead_of_running_with_partial_input() {
    let input = "x".repeat(1024 * 1024);
    let outcome = execute_worker_hook("exec 0<&-; sleep 0.01", &input, None, 5_000).await;
    assert_eq!(outcome.exit_code, -1);
    assert!(outcome.stderr.contains("failed to write hook input"));
    assert!(!outcome.timed_out);
}

#[tokio::test]
async fn hook_receives_complete_input_and_eof() {
    let input = r#"{"event":"pre_tool","tool":"read"}"#;
    let outcome = execute_worker_hook("cat", input, None, 5_000).await;
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(outcome.stdout, input);
    assert!(outcome.stderr.is_empty());
    assert!(!outcome.timed_out);
}

async fn call(
    to_worker: &mut (impl AsyncWrite + Unpin),
    from_worker: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
    id: u64,
    name: &str,
    input: Value,
    dir: &std::path::Path,
    read_only_checkout: bool,
) -> Frame {
    let frame = Frame::Call {
        id,
        name: name.into(),
        input,
        session_id: "exec-test".into(),
        message_id: "m".into(),
        tool_call_id: format!("call-{id}"),
        working_dir: Some(dir.to_path_buf()),
        supervised_bash: false,
        read_only_checkout,
    };
    let line = serde_json::to_string(&frame).unwrap() + "\n";
    to_worker.write_all(line.as_bytes()).await.unwrap();
    let line = from_worker.next_line().await.unwrap().unwrap();
    serde_json::from_str(&line).unwrap()
}

#[tokio::test]
async fn worker_reports_output_failure_without_waiting_for_input_eof() {
    let (mut to_worker, worker_in) = tokio::io::duplex(4096);
    let (worker_out, from_worker) = tokio::io::duplex(4096);
    drop(from_worker);
    let worker = tokio::spawn(run_worker(worker_in, worker_out));
    let abort = worker.abort_handle();
    let frame = Frame::Call {
        id: 1,
        name: "todo".into(),
        input: Value::Null,
        session_id: "broken-output".into(),
        message_id: "m".into(),
        tool_call_id: "call".into(),
        working_dir: None,
        supervised_bash: false,
        read_only_checkout: false,
    };
    to_worker
        .write_all((serde_json::to_string(&frame).unwrap() + "\n").as_bytes())
        .await
        .unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), worker).await;
    abort.abort();
    assert!(result.is_ok(), "worker waited forever after losing output");
    assert!(result.unwrap().unwrap().is_err());
}

/// The worker performs file and shell work in its own directory, and
/// refuses tools that belong to the runtime.
#[tokio::test]
async fn worker_runs_workspace_tools_and_refuses_runtime_tools() {
    let dir = tempfile::tempdir().unwrap();
    let (mut to_worker, worker_in) = tokio::io::duplex(1 << 16);
    let (worker_out, from_worker) = tokio::io::duplex(1 << 16);
    let worker = tokio::spawn(run_worker(worker_in, worker_out));
    let mut from_worker = BufReader::new(from_worker).lines();

    let denied = call(
        &mut to_worker,
        &mut from_worker,
        0,
        "write",
        serde_json::json!({"file_path": "note.txt", "content": "must not appear\n"}),
        dir.path(),
        true,
    )
    .await;
    let Frame::Result {
        error: Some(error), ..
    } = denied
    else {
        panic!("expected checkout write refusal")
    };
    assert!(error.contains("This is a read-only worker"), "{error}");
    assert!(!dir.path().join("note.txt").exists());

    let wrote = call(
        &mut to_worker,
        &mut from_worker,
        1,
        "write",
        serde_json::json!({"file_path": "note.txt", "content": "from the worker\n"}),
        dir.path(),
        false,
    )
    .await;
    assert!(matches!(
        wrote,
        Frame::Result {
            id: 1,
            error: None,
            ..
        }
    ));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("note.txt")).unwrap(),
        "from the worker\n"
    );

    let ran = call(
        &mut to_worker,
        &mut from_worker,
        2,
        "bash",
        serde_json::json!({"command": "cat note.txt && pwd"}),
        dir.path(),
        true,
    )
    .await;
    let Frame::Result { output, error, .. } = ran else {
        panic!("expected a result")
    };
    assert_eq!(error, None);
    assert!(output.contains("from the worker"), "{output}");
    let real = dir.path().canonicalize().unwrap();
    assert!(output.contains(&*real.to_string_lossy()), "{output}");

    let refused = call(
        &mut to_worker,
        &mut from_worker,
        3,
        "todo",
        serde_json::json!({}),
        dir.path(),
        false,
    )
    .await;
    let Frame::Result { error, .. } = refused else {
        panic!("expected a result")
    };
    assert!(error.unwrap().contains("does not run in the execution"));

    drop(to_worker);
    worker.await.unwrap().unwrap();
    WORKER_MODE.store(false, Ordering::Relaxed);
}

#[tokio::test]
async fn worker_probes_env_and_runs_shell_hooks() {
    let dir = tempfile::tempdir().unwrap();
    let (mut to_worker, worker_in) = tokio::io::duplex(1 << 16);
    let (worker_out, from_worker) = tokio::io::duplex(1 << 16);
    let worker = tokio::spawn(run_worker(worker_in, worker_out));
    let mut from_worker = BufReader::new(from_worker).lines();

    let probe = Frame::ProbeEnv {
        id: 10,
        working_dir: Some(dir.path().to_path_buf()),
    };
    to_worker
        .write_all((serde_json::to_string(&probe).unwrap() + "\n").as_bytes())
        .await
        .unwrap();
    let line = from_worker.next_line().await.unwrap().unwrap();
    let Frame::EnvInfo { id: 10, info } = serde_json::from_str(&line).unwrap() else {
        panic!("expected EnvInfo frame, got {line}");
    };
    assert_eq!(info.os, std::env::consts::OS);
    assert_eq!(info.arch, std::env::consts::ARCH);
    assert_eq!(info.working_dir.as_deref(), Some(dir.path()));

    let hook = Frame::RunHook {
        id: 11,
        command: "cat && pwd".into(),
        stdin_json: r#"{"event":"pre_tool"}"#.into(),
        working_dir: Some(dir.path().to_path_buf()),
        timeout_ms: 5_000,
    };
    to_worker
        .write_all((serde_json::to_string(&hook).unwrap() + "\n").as_bytes())
        .await
        .unwrap();
    let line = from_worker.next_line().await.unwrap().unwrap();
    let Frame::HookResult { id: 11, outcome } = serde_json::from_str(&line).unwrap() else {
        panic!("expected HookResult frame, got {line}");
    };
    assert_eq!(outcome.exit_code, 0);
    assert!(!outcome.timed_out);
    assert!(outcome.stdout.contains("pre_tool"), "{}", outcome.stdout);

    drop(to_worker);
    worker.await.unwrap().unwrap();
    WORKER_MODE.store(false, Ordering::Relaxed);
}

#[tokio::test]
async fn per_session_worker_registration_isolates_routing() {
    WORKER_MODE.store(false, Ordering::Relaxed);
    assert!(!has_remote_worker("session-local-only"));
    register_session_worker("session-remote-1", "cat", Some(PathBuf::from("/tmp/w1")));
    assert!(has_remote_worker("session-remote-1"));
    assert!(routes("bash", "session-remote-1"));
    assert!(!routes("todo", "session-remote-1"));
    assert!(!has_remote_worker("session-local-only"));
    unregister_session_worker("session-remote-1").await;
    assert!(!has_remote_worker("session-remote-1"));
}
