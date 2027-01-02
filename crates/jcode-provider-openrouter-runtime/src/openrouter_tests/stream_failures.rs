use super::*;

async fn forbidden_response_error(body: &'static str, auth: ProviderAuth) -> String {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        socket.read_exact(&mut vec![0; length]).await.unwrap();
        let response = format!(
            "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        );
        socket
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
    });
    let (tx, _rx) = mpsc::channel(8);
    let error = stream_response(
        Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .unwrap(),
        base,
        auth,
        false,
        "fixture",
        &mut serde_json::json!({"model":"fixture","messages":[],"stream":true}),
        false,
        false,
        tx,
        Arc::new(Mutex::new(None)),
        "fixture".into(),
        false,
        &mut AttemptUsage::default(),
    )
    .await
    .unwrap_err()
    .to_string();
    server.await.unwrap();
    assert!(error.contains("status: 403"), "{error}");
    error
}

fn fake_bearer_auth() -> ProviderAuth {
    ProviderAuth::AuthorizationBearer {
        token: "fixture".into(),
        label: "fixture bearer".into(),
    }
}

#[tokio::test]
async fn content_filter_403_explains_refusal_not_api_key() {
    for body in [
        r#"{"error":{"message":"Request blocked by content filter: [CREDIT_CARD]"}}"#,
        r#"{"error":{"message":"Request denied","code":"content_filter"}}"#,
    ] {
        let error = forbidden_response_error(body, fake_bearer_auth()).await;
        let hint = error.lines().last().unwrap();
        assert!(
            hint.contains("content filter") && hint.contains("request text"),
            "{error}"
        );
        assert!(!hint.contains("API key"), "{error}");
    }
}

#[tokio::test]
async fn plain_403_diagnosis_respects_auth_mode() {
    let body = r#"{"error":{"message":"Forbidden"}}"#;
    let authenticated = forbidden_response_error(body, fake_bearer_auth()).await;
    assert!(
        authenticated.lines().last().unwrap().contains("API key"),
        "{authenticated}"
    );

    let local = forbidden_response_error(
        body,
        ProviderAuth::None {
            label: "local endpoint (no auth)".into(),
        },
    )
    .await;
    let hint = local.lines().last().unwrap();
    assert!(
        hint.contains("access policy") && !hint.contains("API key"),
        "{local}"
    );
}

#[test]
fn opencode_go_exhausted_five_hour_allowance_does_not_retry() {
    let error = r#"openai-compatible chat request failed
status: 429 too many requests
response: {"type":"error","error":{"type":"gousagelimiterror","message":"opencode go usage limit reached (5-hour, resets in 3h 40m)."}}"#;
    assert!(!is_retryable_error(error));
}

#[test]
fn local_endpoint_hint_mentions_ollama_actions() {
    let hint = local_endpoint_troubleshooting_hint("http://localhost:11434/v1", "llama3.2");
    assert!(hint.contains("ollama serve"));
    assert!(hint.contains("ollama pull"));
    assert!(hint.contains("--provider ollama"));
}

#[test]
fn local_endpoint_hint_mentions_lm_studio_server() {
    let hint = local_endpoint_troubleshooting_hint("http://127.0.0.1:1234/v1", "local-model");
    assert!(hint.contains("LM Studio"));
    assert!(hint.contains("Local Server"));
    assert!(hint.contains("/v1/models"));
}

/// #1596: an OpenAI-compatible provider answering 529 "heavy usage" (or
/// any other 5xx) must be retried, not fail the turn on the first try.
#[test]
fn every_5xx_status_including_529_is_retryable() {
    let body = r#"data: {"error":{"message":"We're experiencing heavy usage right now, please try again in a moment.","type":"server_error"}}"#;
    for status in [
        "500 internal server error",
        "502 bad gateway",
        "503 service unavailable",
        "520 <unknown status code>",
        "529 <unknown status code>",
    ] {
        let err = format!(
              "openai-compatible chat request failed\n  endpoint: https://compat.example.test/v1/chat/completions\n  model: glm-5.3\n  auth: compat_api_key\n  status: {status}\n  response: {body}"
          )
          .to_lowercase();
        assert!(is_retryable_error(&err), "{status} must be retried");
    }
}

#[test]
fn server_error_hint_points_at_provider_not_network() {
    let hint = http_status_hint(529, "https://compat.example.test/v1", "glm-5.3", "");
    assert!(hint.contains("overloaded"), "{hint}");
    assert!(!hint.contains("check network"), "{hint}");
    // This hint is constructed even on the first attempt with a budget of one.
    assert!(!hint.contains("already retried"), "{hint}");
}

#[test]
fn parsed_http_status_extracts_code() {
    assert_eq!(
        parsed_http_status("status: 402 payment required"),
        Some(402)
    );
    assert_eq!(parsed_http_status("  status:404 not found"), Some(404));
    assert_eq!(parsed_http_status("no status here"), None);
    // Embedded numbers elsewhere must not be misread as a status.
    assert_eq!(parsed_http_status("you requested 65536 tokens"), None);
}

#[test]
fn payment_required_is_not_retryable() {
    let err = "openai-compatible chat request failed\n  endpoint: \
          https://openrouter.ai/api/v1/chat/completions\n  model: openai/gpt-5.4\n  \
          auth: openrouter_api_key\n  status: 402 payment required\n  response: \
          {\"error\":{\"message\":\"this request requires more credits, or fewer \
          max_tokens. you requested up to 65536 tokens, but can only afford 34424\"}}";
    assert!(!is_retryable_error(err));
}

/// Field report: OpenCode Zen free models answer 429 FreeUsageLimitError.
/// That was retried 8 times with backoff, so `jcode run` printed nothing.
#[test]
fn exhausted_quota_429_fails_fast_but_rate_limit_429_retries() {
    let quota = "openai-compatible chat request failed\n  status: 429 Too Many Requests\n  response: {\"type\":\"error\",\"error\":{\"type\":\"FreeUsageLimitError\",\"message\":\"Free usage limit reached.\"}}"
          .to_lowercase();
    assert!(!is_retryable_error(&quota));
    let openai =
        "status: 429 too many requests\n  response: {\"error\":{\"code\":\"insufficient_quota\"}}";
    assert!(!is_retryable_error(openai));
    let rate = "status: 429 too many requests\n  response: {\"error\":{\"message\":\"rate limit exceeded, retry in 2s\"}}";
    assert!(is_retryable_error(rate));
}

#[test]
fn client_errors_are_not_retryable() {
    for status in [400u16, 401, 402, 403, 404, 405, 406, 422] {
        let err = format!("chat request failed\n  status: {status} client error");
        assert!(
            !is_retryable_error(&err),
            "status {status} should not be retryable"
        );
    }
}

#[test]
fn server_errors_remain_retryable() {
    assert!(is_retryable_error(
        "chat request failed\n  status: 503 service unavailable"
    ));
    assert!(is_retryable_error(
        "chat request failed\n  status: 500 internal server error"
    ));
    // Provider overload messages should still be retried.
    assert!(is_retryable_error("overloaded"));
}

#[test]
fn http_429_is_retryable_without_rate_limit_words_in_body() {
    assert!(is_retryable_error(
        "chat request failed\n  status: 429 unknown\n  response: {}"
    ));
}

/// A 402 means the server answered: the hint must name the billing limit,
/// not send the user to check their network.
#[test]
fn status_hint_names_billing_for_402_not_network() {
    let hint = http_status_hint(402, "https://apiduck.servepics.com/v1", "glm-5.3", "");
    assert!(hint.contains("billing limit"), "{hint}");
    assert!(hint.contains("/model"), "{hint}");
    assert!(!hint.contains("network connectivity"), "{hint}");

    for status in [401u16, 403] {
        let hint = http_status_hint(status, "https://api.example.com/v1", "m", "");
        assert!(hint.contains("API key"), "{status}: {hint}");
        assert!(!hint.contains("network connectivity"), "{status}: {hint}");
    }
    assert!(http_status_hint(404, "https://api.example.com/v1", "m", "").contains("/v1"));
    // Local servers keep their own advice (e.g. `ollama pull` for a 404).
    assert!(
        http_status_hint(404, "http://localhost:11434/v1", "llama3.2", "").contains("ollama pull")
    );
    assert!(
        http_status_hint(503, "http://localhost:11434/v1", "llama3.2", "").contains("ollama serve")
    );
}
