use super::*;

const GATEWAY: &str = "https://runtime.example.invalid";
const API_BASE: &str = "https://runtime.example.invalid/v1";

use crate::message::Message;
use crate::serverless_client::conversation::prepare_turn;

fn grant(tenant: &str, provider: &str) -> String {
    format!(
        "{tenant}:{provider}:{}.{}",
        now_unix_s() + 3600,
        "a".repeat(64)
    )
}

fn lifecycle() -> GrantLifecycle {
    GrantLifecycle::new(
        GATEWAY.into(),
        grant("alice", "openai"),
        "openai".into(),
        "alice".into(),
    )
}

fn synthetic(tenant: &str, value: &str) -> Login {
    login(
        tenant,
        false,
        || Some(API_BASE.into()),
        || Some(tenant.into()),
        || Some(value.into()),
    )
    .unwrap()
}

#[test]
fn eligibility_is_canonical_scoped_native_and_non_worker() {
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let _gateway = jcode_env::EnvVarGuard::set("JCODE_SERVERLESS_URL", GATEWAY);
    let _base = jcode_env::EnvVarGuard::set("JCODE_API_BASE", API_BASE);

    let mut lifecycle = lifecycle();
    let (prompt, context) = prepare_turn(&[Message::user("hello")], "").unwrap();
    let mut request = TurnRequest {
        prompt,
        plan_title: None,
        provider: "openai".into(),
        context: Some(context),
    };
    let valid = grant("alice", "openai");
    for url in [
        "http://runtime.example.invalid",
        "https://runtime.example.invalid/",
        "https://runtime.example.invalid:443",
        "https://runtime.example.invalid.invalid",
        "https://runtime.example.invalid@other.invalid",
        "https://runtime.example.invalid/prefix",
        "https://runtime.example.invalid?signature=custom",
        "https://runtime.example.invalid#fragment",
        "https://127.0.0.1",
    ] {
        assert!(!lifecycle.eligible(url, "session", &valid, &request));
    }
    for session in ["", "../turn", "s?sig=custom", "s#other", "s%2Fturn"] {
        assert!(!lifecycle.eligible(GATEWAY, session, &valid, &request));
    }
    for invalid in [
        grant("bob", "openai"),
        grant("alice", "anthropic"),
        format!("alice:openai:1.{}", "a".repeat(64)),
        "unsigned".into(),
    ] {
        assert!(!lifecycle.eligible(GATEWAY, "session", &invalid, &request));
    }
    for provider in ["openai", "anthropic", "worker", "other"] {
        request.provider = provider.into();
        assert_eq!(
            lifecycle.eligible(GATEWAY, "session", &grant("alice", provider), &request),
            matches!(provider, "openai" | "anthropic")
        );
    }
    request.provider = "openai".into();
    lifecycle.gateway_url = "https://custom.invalid".into();
    assert!(!lifecycle.eligible(GATEWAY, "session", &valid, &request));
    lifecycle.gateway_url = GATEWAY.into();
    request.context.as_mut().unwrap().inference_binding = Some("worker".into());
    assert!(!lifecycle.eligible(GATEWAY, "session", &valid, &request));
    request.context.as_mut().unwrap().inference_binding = None;
    request.context.as_mut().unwrap().worker_handles_tools = true;
    assert!(!lifecycle.eligible(GATEWAY, "session", &valid, &request));
    request.context = None;
    assert!(!lifecycle.eligible(GATEWAY, "session", &valid, &request));
}

#[test]
fn restricted_relay_unconfigured_api_or_unknown_account_never_read_a_key() {
    let unexpected = || -> Option<String> { panic!("unexpected lookup") };
    assert!(login("alice", true, unexpected, unexpected, unexpected).is_none());
    assert!(login("alice", false, || None, unexpected, unexpected).is_none());
    for account in [None, Some("bob".into())] {
        assert!(
            login(
                "alice",
                false,
                || Some(API_BASE.into()),
                || account,
                unexpected
            )
            .is_none()
        );
    }
    for key in [
        None,
        Some("".into()),
        Some("x y".into()),
        Some("x\r\ny".into()),
        Some("x".repeat(4097)),
    ] {
        assert!(
            login(
                "alice",
                false,
                || Some(API_BASE.into()),
                || Some("alice".into()),
                || key
            )
            .is_none()
        );
    }
}

#[tokio::test]
async fn discovery_is_a_sensitive_read_only_get_without_a_grant_or_launch() {
    let login = login(
        "alice",
        false,
        || Some(API_BASE.into()),
        || Some("alice".into()),
        || Some("synthetic-token".into()),
    )
    .unwrap();
    let request = discovery_request(&direct_client().unwrap(), login)
        .build()
        .unwrap();
    assert_eq!(request.method(), reqwest::Method::GET);
    assert_eq!(
        request.url().as_str(),
        "https://runtime.example.invalid/v1/cloud/execution"
    );
    assert_eq!(request.timeout(), Some(&DEADLINE));
    assert!(request.body().is_none());
    assert_eq!(request.headers().len(), 1);
    assert_eq!(request.headers()[AUTHORIZATION], "Bearer synthetic-token");
    assert!(request.headers()[AUTHORIZATION].is_sensitive());
    assert!(!format!("{request:?}").contains("synthetic-token"));
}

async fn unexpected_probe(_: Login) -> Option<bool> {
    panic!("unexpected duplicate discovery")
}

#[tokio::test(start_paused = true)]
async fn enrollment_is_short_lived_and_bound_to_the_current_account_and_key() {
    let lifecycle = lifecycle();
    let fork = lifecycle.clone();
    let first = |tenant: &str| Some(synthetic(tenant, "one"));
    let enabled = lifecycle
        .enrollment_with(first, |login| async move {
            let bearer = login.bearer;
            assert!(bearer.is_sensitive());
            assert_eq!(bearer, "Bearer one");
            Some(true)
        })
        .await
        .unwrap();
    assert!(
        fork.enrollment_with(first, unexpected_probe)
            .await
            .is_some()
    );
    assert!(
        enabled
            .authorize(synthetic("alice", "one"))
            .unwrap()
            .is_sensitive()
    );
    assert!(enabled.authorize(synthetic("bob", "one")).is_none());
    assert!(enabled.authorize(synthetic("alice", "two")).is_none());
    assert!(
        fork.enrollment_with(|_| None, unexpected_probe)
            .await
            .is_none()
    );
    let second = |tenant: &str| Some(synthetic(tenant, "two"));
    assert!(
        fork.enrollment_with(second, |_| async { Some(false) })
            .await
            .is_none()
    );
    assert!(
        lifecycle
            .enrollment_with(second, unexpected_probe)
            .await
            .is_none()
    );
    tokio::time::advance(TTL).await;
    assert!(enabled.authorize(synthetic("alice", "one")).is_none());
    assert!(
        fork.enrollment_with(second, |_| async { Some(true) })
            .await
            .is_some()
    );
}

#[tokio::test(start_paused = true)]
async fn unavailable_discovery_is_bounded_and_does_not_stall_every_turn() {
    let lifecycle = lifecycle();
    let load = |tenant: &str| Some(synthetic(tenant, "one"));
    let start = Instant::now();
    assert!(
        lifecycle
            .enrollment_with(load, |_| std::future::pending())
            .await
            .is_none()
    );
    assert!(start.elapsed() <= DEADLINE + Duration::from_millis(1));
    assert!(
        lifecycle
            .enrollment_with(load, unexpected_probe)
            .await
            .is_none()
    );
    tokio::time::advance(ERROR_COOLDOWN).await;
    assert!(
        lifecycle
            .enrollment_with(load, |_| async { Some(true) })
            .await
            .is_some()
    );
}

#[tokio::test]
async fn only_bounded_successful_enrollment_objects_can_enable_sandbox() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/status", listener.local_addr().unwrap());
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let too_large = format!("{{\"enabled\":true}}{}", " ".repeat(MAX_RESPONSE));
    for (status, body, expected) in [
        ("200 OK", r#"{"enabled":true}"#, Some(true)),
        ("200 OK", r#"{"enabled":false}"#, Some(false)),
        ("200 OK", "{}", None),
        ("200 OK", "[true]", None),
        ("200 OK", r#"{"enabled":"true"}"#, None),
        ("200 OK", r#"{"enabled":false,"enabled":true}"#, None),
        ("200 OK", too_large.as_str(), None),
        ("307 Temporary Redirect", r#"{"enabled":true}"#, None),
        ("403 Forbidden", r#"{"enabled":true}"#, None),
    ] {
        let reply = async {
            let mut socket = BufReader::new(listener.accept().await.unwrap().0);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(socket.read_line(&mut headers).await.unwrap(), 0);
            }
            // No Content-Length: the running byte limit must suffice.
            socket
                .get_mut()
                .write_all(
                    format!("HTTP/1.1 {status}\r\nConnection: close\r\n\r\n{body}").as_bytes(),
                )
                .await
                .unwrap();
        };
        let ((), result) = tokio::join!(reply, async {
            read_enrollment(client.get(&url).send().await.unwrap()).await
        });
        assert_eq!(result, expected);
    }
}

#[test]
fn account_credentials_require_an_explicit_gateway_and_matching_https_origin() {
    use jcode_env::EnvVarGuard as Env;
    let _sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let _gateway = Env::remove("JCODE_SERVERLESS_URL");
    let _base = Env::set("JCODE_API_BASE", API_BASE);
    assert!(!trusted_gateway(GATEWAY));
    let _configured = Env::set("JCODE_SERVERLESS_URL", GATEWAY);
    assert!(trusted_gateway(GATEWAY));
    for base in [
        "https://other.invalid/v1",
        "https://runtime.example.invalid:444/v1",
        "http://runtime.example.invalid/v1",
        "https://runtime.example.invalid/v1?sig=custom",
        "https://runtime.example.invalid/v1#fragment",
        "https://user@runtime.example.invalid/v1",
    ] {
        let _base = Env::set("JCODE_API_BASE", base);
        assert!(!trusted_gateway(GATEWAY));
    }
}
