use super::*;
use std::io::{Read, Write};

pub(super) struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);
impl EnvGuard {
    pub(super) fn set(values: &[(&'static str, &str)]) -> Self {
        let mut previous = Vec::new();
        for (key, value) in values {
            previous.push((*key, jcode_env::var_os(key)));
            crate::env::set_var(key, value);
        }
        Self(previous)
    }
}
impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in &self.0 {
            if let Some(value) = value {
                crate::env::set_var(key, value);
            } else {
                crate::env::remove_var(key);
            }
        }
    }
}

pub(super) fn fake_endpoint() -> (String, std::sync::mpsc::Receiver<serde_json::Value>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        loop {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut bytes = Vec::new();
            let (body_start, length) = loop {
                let mut buffer = [0; 8192];
                let n = stream.read(&mut buffer).unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&buffer[..n]);
                if let Some(start) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    let header = String::from_utf8_lossy(&bytes[..start]);
                    let len = header.lines().find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    });
                    if len.is_none() && header.starts_with("GET ") {
                        let response = r#"{"data":[]}"#;
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", response.len(), response).unwrap();
                        break (start + 4, None);
                    }
                    break (start + 4, Some(len.expect("POST content length")));
                }
            };
            let Some(length) = length else {
                continue;
            };
            while bytes.len() < body_start + length {
                let mut buffer = [0; 8192];
                let n = stream.read(&mut buffer).unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&buffer[..n]);
            }
            let body: serde_json::Value =
                serde_json::from_slice(&bytes[body_start..body_start + length]).unwrap();
            let response = "data: [DONE]\n\n";
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", response.len(), response).unwrap();
            tx.send(body).unwrap();
            break;
        }
    });
    (format!("http://{address}/v1"), rx)
}

async fn worker_http_tools(
    provider: Arc<dyn Provider>,
    rx: std::sync::mpsc::Receiver<serde_json::Value>,
    route: &str,
) {
    let registry = Registry::new(provider.clone()).await;
    let mut worker = Agent::new(provider, registry);
    worker.mark_swarm_worker().expect("mark swarm worker");
    // Capture the request while the turn runs, then cancel the fake response
    // rather than waiting for retry logic on the intentionally empty SSE body.
    let mut capture = tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(15)));
    let body = tokio::select! {
        result = &mut capture => result.unwrap().expect("capture provider request"),
        _ = worker.run_once_capture("inspect tools") => capture.await.unwrap().expect("capture provider request"),
    };
    let (expected_model, runner, other_runner) = match route {
        "openai" => ("gpt-6.1-sol", "exec", "codemode"),
        "opencode-go" => ("deepseek-v4.1-flash", "codemode", "exec"),
        _ => panic!("unexpected route {route}"),
    };
    assert_eq!(body["model"], expected_model, "wrong {route} model");
    let tools = body["tools"].as_array().expect("tools array");
    let has_tool = |name: &str| {
        tools
            .iter()
            .any(|tool| tool["name"] == name || tool["function"]["name"] == name)
    };
    for name in ["agentgrep", runner] {
        assert!(has_tool(name), "{route}: missing {name}");
    }
    assert!(!has_tool(other_runner), "{route}: leaked {other_runner}");
}

#[tokio::test]
async fn worker_http_capture_real_openai_and_opencode_go_routes() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (base, rx) = fake_endpoint();
    let _env = EnvGuard::set(&[
        ("JCODE_RUNTIME_PROVIDER", "openai-api"),
        ("OPENAI_API_KEY", "sk-test"),
        ("OPENCODE_GO_API_KEY", "test-key"),
        ("JCODE_OPENAI_MODEL", "gpt-6.1-sol"),
        ("JCODE_OPENAI_API_BASE", &base),
        ("JCODE_OPENAI_TRANSPORT", "https"),
    ]);
    let credentials = crate::auth::codex::CodexCredentials {
        access_token: "sk-test".into(),
        refresh_token: String::new(),
        id_token: None,
        account_id: None,
        expires_at: None,
    };
    let provider: Arc<dyn Provider> = Arc::new(jcode_provider_openai_runtime::OpenAIProvider::new(
        credentials,
    ));
    worker_http_tools(provider, rx, "openai").await;

    let (base, rx) = fake_endpoint();
    let profile = crate::provider_catalog::OpenAiCompatibleProfile {
        api_base: Box::leak(base.into_boxed_str()),
        requires_api_key: false,
        default_model: Some("deepseek-v4.1-flash"),
        ..crate::provider_catalog::OPENCODE_GO_PROFILE
    };
    let provider: Arc<dyn Provider> = Arc::new(jcode_provider_openrouter_runtime::OpenRouterProvider::new_openai_compatible_profile_runtime(profile).unwrap());
    worker_http_tools(provider, rx, "opencode-go").await;
}

/// Every POST gets a partial streamed answer, then the connection drops
/// mid-stream: a transient fault the provider replays after a rollback.
fn midstream_fault_endpoint() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&posts);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0; 8192];
            // The whole request, so the fault comes after output, not while
            // the client is still sending.
            let complete = |bytes: &[u8]| {
                let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
                    return false;
                };
                let headers = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                let length = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .map_or(0, |value| value.trim().parse::<usize>().unwrap());
                bytes.len() >= end + 4 + length
            };
            while !complete(&bytes) {
                let n = stream.read(&mut buffer).unwrap_or(0);
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&buffer[..n]);
            }
            if bytes.starts_with(b"GET ") {
                let body = r#"{"data":[]}"#;
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                continue;
            }
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let chunk = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n";
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{chunk}\r\n",
                chunk.len()
            );
            let _ = stream.flush();
            // Dropped without ending the chunked body: an unexpected EOF.
        }
    });
    (format!("http://{address}"), posts)
}

/// Runs one turn of a worker with `limits` and `seeded` priced requests already
/// spent, against a provider whose every attempt fails after partial output.
/// Returns how many requests reached the provider, the turn error and usage.
async fn faulty_worker_turn(
    limits: jcode_session_types::SpawnLimits,
    seeded: u32,
) -> (usize, anyhow::Error, jcode_session_types::SpawnUsage) {
    let sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (base, posts) = midstream_fault_endpoint();
    std::fs::write(
        crate::config::Config::path().unwrap(),
        format!("[provider]\nmax_retries = 3\n\n[api_key_profiles.opencode-go]\nbase_url = \"{base}/v1\"\n"),
    )
    .unwrap();
    crate::config::invalidate_config_cache();
    sandbox
        .write_openai_compatible_api_key(crate::provider_catalog::OPENCODE_GO_PROFILE, "sk-test")
        .unwrap();
    let provider: Arc<dyn Provider> = Arc::new(
        jcode_provider_openrouter_runtime::OpenRouterProvider::new_openai_compatible_profile_runtime(
            crate::provider_catalog::OPENCODE_GO_PROFILE,
        )
        .unwrap(),
    );
    let registry = Registry::new(provider.clone()).await;
    let mut worker = Agent::new(provider, registry);
    worker
        .prepare_swarm_worker(
            None,
            None,
            crate::session::SwarmWorkerSetup {
                isolation: Default::default(),
                approval: None,
                speed: jcode_message_types::WorkerSpeedStatus {
                    requested: Default::default(),
                    effective: Default::default(),
                    reason: None,
                },
                speed_selection: None,
                profile: None,
                grant: Some(jcode_session_types::SpawnGrant {
                    limits,
                    ..Default::default()
                }),
            },
        )
        .unwrap();
    for _ in 0..seeded {
        worker.session.reserve_spawn_request().unwrap();
        worker
            .session
            .book_spawn_attempt(0, 0, jcode_session_types::SpawnAttemptCost::NotSent)
            .unwrap();
    }

    let error = tokio::time::timeout(Duration::from_secs(60), worker.run_once_capture("go"))
        .await
        .expect("the turn ends")
        .unwrap_err();
    // A replay would arrive after the provider's one-second backoff.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    crate::config::invalidate_config_cache();
    let posts = posts.load(std::sync::atomic::Ordering::SeqCst);
    (posts, error, worker.session.spawn_usage())
}

#[tokio::test]
async fn a_cost_limited_worker_refuses_a_transport_replay_of_an_unpriced_attempt() {
    let (posts, error, usage) = faulty_worker_turn(
        jcode_session_types::SpawnLimits {
            cost_usd_milli: Some(1_000_000),
            ..Default::default()
        },
        0,
    )
    .await;
    assert_eq!(
        posts, 1,
        "the unpriced partial attempt was replayed: {error:#}"
    );
    assert!(format!("{error:#}").contains("limit: cost"), "{error:#}");
    assert_eq!(
        (usage.requests, usage.unknown_cost_attempts),
        (1, 1),
        "{usage:?}"
    );
}

#[tokio::test]
async fn a_worker_in_its_closing_window_refuses_a_replay_of_an_unpriced_attempt() {
    // Two priced requests against a limit of one: the turn opens at 150%,
    // so its first request is a closing request.
    let (posts, error, usage) = faulty_worker_turn(
        jcode_session_types::SpawnLimits {
            requests: Some(1),
            cost_usd_milli: Some(1_000_000),
            ..Default::default()
        },
        2,
    )
    .await;
    assert_eq!(
        posts, 1,
        "the unpriced closing request was replayed: {error:#}"
    );
    assert!(format!("{error:#}").contains("limit: cost"), "{error:#}");
    assert_eq!(
        (usage.requests, usage.unknown_cost_attempts),
        (3, 1),
        "{usage:?}"
    );
}

#[tokio::test]
async fn a_zero_limit_grants_no_request_and_no_closing_window() {
    let (posts, error, usage) = faulty_worker_turn(
        jcode_session_types::SpawnLimits {
            requests: Some(0),
            ..Default::default()
        },
        0,
    )
    .await;
    assert_eq!(posts, 0, "a zero request limit sent a request: {error:#}");
    assert!(
        format!("{error:#}").contains("limit: requests"),
        "{error:#}"
    );
    assert_eq!(usage.requests, 0, "{usage:?}");
}
