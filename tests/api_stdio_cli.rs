#![cfg(unix)]
//! Native CLI boundary, using a fake daemon and fully isolated state/config.
use jcode_harness_api::{
    API_VERSION_MAJOR, ApiEvent, ApiRequest, ClientFrame, ServerFrame, TRANSCRIBE_CAPABILITY,
};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::{Child, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

const SESSION: &str = "test-owned-or-attached";

fn exercise_stdio(close_daemon_first: bool, cleanup_case: Option<(bool, bool)>) {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let runtime = root.path().join("run");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&runtime).unwrap();
    let socket = runtime.join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let connections = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let accepted = connections.clone();
    let (cleanup_tx, cleanup_rx) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            let reader = stream.try_clone().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let cleanup_tx = cleanup_tx.clone();
            std::thread::spawn(move || {
                let mut session_stream = false;
                let mut cancelled = false;
                for line in BufReader::new(reader).lines().map_while(Result::ok) {
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if request["type"] == "ping" {
                        let pong = serde_json::json!({"type":"pong","id":request["id"]});
                        if writeln!(writer, "{pong}").is_err() {
                            break;
                        }
                    } else if request["type"] == "state" {
                        session_stream = true;
                        let state = serde_json::json!({"type":"state","id":request["id"],"session_id":SESSION,"is_processing":true});
                        if writeln!(writer, "{state}").is_err() {
                            break;
                        }
                    } else if request["type"] == "cancel" {
                        cancelled = true;
                    }
                }
                if session_stream {
                    let _ = cleanup_tx.send(cancelled);
                }
            });
            accepted.lock().unwrap().push(stream);
        }
    });
    let mut child = ChildGuard(
        jcode_env::command(env!("CARGO_BIN_EXE_jcode"))
            .current_dir(root.path())
            .env_clear()
            .env("HOME", root.path())
            .env("JCODE_HOME", &home)
            .env("JCODE_RUNTIME_DIR", &runtime)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("JCODE_NO_TELEMETRY", "1")
            .env("JCODE_SOCKET", &socket)
            .env("JCODE_API_SOCKET", runtime.join("unused-api.sock"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env("PATH", "/usr/bin:/bin")
            .args(["--no-update", "api", "--stdio"])
            .args(
                cleanup_case
                    .filter(|(enabled, _)| *enabled)
                    .map(|_| "--cleanup-on-eof"),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut input = child.0.stdin.take().unwrap();
    let output = child.0.stdout.take().unwrap();
    let stderr = child.0.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let stdout_reader = std::thread::spawn(move || {
        for line in BufReader::new(output).lines() {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let stderr_reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut text = String::new();
        BufReader::new(stderr).read_to_string(&mut text).unwrap();
        text
    });
    let send = |input: &mut std::process::ChildStdin, id, request| {
        writeln!(
            input,
            "{}",
            serde_json::to_string(&ClientFrame::new(id, request)).unwrap()
        )
        .unwrap();
        input.flush().unwrap();
    };
    send(
        &mut input,
        1,
        ApiRequest::Hello {
            min_version: API_VERSION_MAJOR,
            max_version: API_VERSION_MAJOR,
            client: "isolated-stdio-cli-test".into(),
            supports_inline_html: false,
            supports_tool_output_delta: false,
            supports_user_response: false,
            supports_session_busy: false,
            supports_applets: None,
        },
    );
    let hello = rx
        .recv_timeout(Duration::from_secs(15))
        .expect("CLI hello deadline");
    let hello: ServerFrame =
        serde_json::from_str(&hello).expect("stdout must contain only API JSON");
    let ApiEvent::HelloOk { capabilities, .. } = hello.event else {
        panic!("expected hello_ok, got {:?}", hello.event);
    };
    assert!(
        capabilities.iter().any(|cap| cap == TRANSCRIBE_CAPABILITY),
        "the jcode binary must install its voice backend: {capabilities:?}"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while connections.lock().unwrap().len() < 2 {
        assert!(Instant::now() < deadline, "daemon dial deadline");
        std::thread::sleep(Duration::from_millis(5));
    }
    send(&mut input, 2, ApiRequest::Ping);
    let pong: ServerFrame =
        serde_json::from_str(&rx.recv_timeout(Duration::from_secs(5)).unwrap()).unwrap();
    assert!(matches!(pong.event, ApiEvent::Pong));
    if let Some((_, owned)) = cleanup_case {
        let request = if owned {
            serde_json::json!({"v":1,"id":3,"req":"create_session"})
        } else {
            serde_json::json!({"v":1,"id":3,"req":"attach_session","session_id":SESSION})
        };
        writeln!(input, "{request}").unwrap();
        input.flush().unwrap();
        let reply = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&reply).unwrap()["ev"],
            "attached"
        );
        drop(input);
    } else if close_daemon_first {
        for connection in connections.lock().unwrap().iter() {
            let _ = connection.shutdown(std::net::Shutdown::Both); // the bridge may have closed it already
        }
    } else {
        drop(input);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "stdio CLI did not exit when a peer closed"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    stdout_reader.join().unwrap();
    let stderr = stderr_reader.join().unwrap();
    assert!(status.success(), "CLI status {status}: {stderr}");
    if let Some((enabled, owned)) = cleanup_case {
        let expected = enabled && owned;
        assert_eq!(
            cleanup_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            expected
        );
        let archive = home.join("sdk-archive.json");
        if expected {
            let archive: serde_json::Value =
                serde_json::from_slice(&std::fs::read(archive).unwrap()).unwrap();
            assert!(archive["sessions"][SESSION].is_number());
        } else {
            assert!(!archive.exists());
        }
    }
    assert!(
        !runtime.join("unused-api.sock").exists(),
        "stdio must not create an API listener"
    );
}

#[test]
fn api_stdio_cli_serves_protocol_and_exits_when_stdin_closes() {
    exercise_stdio(false, None);
}

#[test]
fn api_stdio_cli_exits_on_daemon_eof_even_with_stdin_open() {
    exercise_stdio(true, None);
}

#[test]
fn api_stdio_eof_cleanup_requires_opt_in_and_session_ownership() {
    for case in [(true, true), (true, false), (false, true)] {
        exercise_stdio(false, Some(case));
    }
}
