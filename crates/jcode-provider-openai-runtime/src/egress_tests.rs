//! A credential's egress decides which socket its OpenAI requests use.

use super::*;
use jcode_base::auth::{codex, test_sandbox::AuthTestSandbox};
use jcode_base::egress::fixture::{Proxy, Upstream, install_config};
use jcode_base::egress::transport;
use tokio::net::TcpListener;

const COMPLETED: &str = "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n";

struct Env(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl Env {
    fn set(vars: &[(&'static str, &str)]) -> Self {
        Self(
            vars.iter()
                .map(|(key, value)| {
                    let previous = jcode_env::var_os(key);
                    jcode_base::env::set_var(key, value);
                    (*key, previous)
                })
                .collect(),
        )
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        for (key, previous) in self.0.drain(..) {
            match previous {
                Some(value) => jcode_base::env::set_var(key, value),
                None => jcode_base::env::remove_var(key),
            }
        }
        jcode_base::config::invalidate_config_cache();
    }
}

async fn dead_proxy_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

/// Whether a request could be started, after draining the stream.
async fn send(provider: &OpenAIProvider) -> bool {
    match provider
        .complete(&[ChatMessage::user("fixture")], &[], "", None)
        .await
    {
        Ok(mut stream) => {
            while futures::StreamExt::next(&mut stream).await.is_some() {}
            true
        }
        Err(_) => false,
    }
}

fn served(upstream: &Upstream) -> usize {
    upstream
        .seen()
        .iter()
        .filter(|request| request.request_line.starts_with("POST "))
        .count()
}

/// The store assigns the label, so the policy names the stored one.
fn account(requested: &str) -> String {
    codex::upsert_account(codex::OpenAiAccount {
        label: requested.into(),
        access_token: format!("fixture-access-{requested}"),
        refresh_token: format!("fixture-refresh-{requested}"),
        id_token: None,
        account_id: None,
        expires_at: None,
        email: None,
    })
    .unwrap()
}

struct ActiveAccount(Option<String>);

impl ActiveAccount {
    fn select(label: &str) -> Self {
        let previous = codex::get_active_account_override();
        codex::set_active_account(label).unwrap();
        Self(previous)
    }
}

impl Drop for ActiveAccount {
    fn drop(&mut self) {
        codex::set_active_account_override(self.0.take());
    }
}

fn posts(proxy: &Proxy) -> usize {
    proxy
        .seen()
        .iter()
        .filter(|line| line.starts_with("POST "))
        .count()
}

#[tokio::test]
async fn oauth_inference_follows_the_active_accounts_egress() {
    let _sandbox = AuthTestSandbox::new().unwrap();
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let proxy = Proxy::start().await;
    let dead = dead_proxy_url().await;
    let upstream = Upstream::start_as("text/event-stream", COMPLETED).await;
    let _env = Env::set(&[
        ("JCODE_TEST_OPENAI_OAUTH_BASE", &upstream.url),
        ("JCODE_RUNTIME_PROVIDER", "openai-oauth"),
        ("JCODE_OPENAI_TRANSPORT", "https"),
    ]);
    let (work, solo, strict, soft) = (
        account("work"),
        account("solo"),
        account("strict"),
        account("soft"),
    );
    install_config(
        &[
            ("corp", proxy.url.as_str(), true),
            ("gone-required", dead.as_str(), true),
            ("gone-optional", dead.as_str(), false),
        ],
        &[
            (&format!("openai:{work}"), "corp"),
            (&format!("openai:{strict}"), "gone-required"),
            (&format!("openai:{soft}"), "gone-optional"),
        ],
    );
    let _work = ActiveAccount::select(&work);
    let provider = OpenAIProvider::new(codex::load_oauth_credentials().unwrap());

    let mut mark = (0, 0);
    let mut moved = || {
        let now = (posts(&proxy), served(&upstream));
        let delta = (now.0 - mark.0, now.1 - mark.1);
        mark = now;
        delta
    };

    assert_eq!(provider.serving_oauth_account_label().as_ref(), Some(&work));
    assert!(send(&provider).await);
    assert!(
        proxy.saw(&format!("POST {}/responses ", upstream.url)),
        "proxy saw {:?}",
        proxy.seen()
    );
    let (through_proxy, at_endpoint) = moved();
    assert!(through_proxy >= 1);
    assert_eq!(
        at_endpoint, through_proxy,
        "every request came via the proxy"
    );

    let _solo = ActiveAccount::select(&solo);
    assert_eq!(provider.serving_oauth_account_label().as_ref(), Some(&work));
    assert!(send(&provider).await);
    let (through_proxy, at_endpoint) = moved();
    assert!(through_proxy >= 1);
    assert_eq!(at_endpoint, through_proxy);

    provider.reload_credentials();
    assert_eq!(provider.serving_oauth_account_label().as_ref(), Some(&solo));
    assert!(send(&provider).await);
    let (through_proxy, at_endpoint) = moved();
    assert_eq!(through_proxy, 0);
    assert!(at_endpoint >= 1);

    // (c) A required proxy that is down sends nothing at all.
    let _strict = ActiveAccount::select(&strict);
    provider.reload_credentials();
    assert_eq!(
        provider.serving_oauth_account_label().as_ref(),
        Some(&strict)
    );
    assert!(!send(&provider).await);
    assert_eq!(moved(), (0, 0));

    let _soft = ActiveAccount::select(&soft);
    provider.reload_credentials();
    assert_eq!(provider.serving_oauth_account_label().as_ref(), Some(&soft));
    assert!(send(&provider).await);
    let (through_proxy, at_endpoint) = moved();
    assert_eq!(through_proxy, 0);
    assert!(at_endpoint >= 1);
}

#[tokio::test]
async fn websocket_tunnels_through_the_account_proxy() {
    let _lock = jcode_base::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = Env::set(&[("JCODE_HOME", home.path().to_str().unwrap())]);
    let proxy = Proxy::start().await;
    let dead = dead_proxy_url().await;
    let (work, solo, strict) = (account("work"), account("solo"), account("strict"));
    install_config(
        &[
            ("corp", proxy.url.as_str(), true),
            ("gone-required", dead.as_str(), true),
        ],
        &[
            (&format!("openai:{work}"), "corp"),
            (&format!("openai:{strict}"), "gone-required"),
        ],
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut accepted = 0;
        while let Ok((tcp, _)) = listener.accept().await {
            accepted += 1;
            tokio::spawn(async move {
                let _ = tokio_tungstenite::accept_async(tcp).await;
            });
            if accepted == 2 {
                break;
            }
        }
        accepted
    });
    let target = format!("ws://{addr}");

    let routed = transport("openai", Some(&work)).await.unwrap();
    connect_ws_via(target.clone(), &routed).await.unwrap();
    assert!(
        proxy.saw(&format!("CONNECT {addr} ")),
        "proxy saw {:?}",
        proxy.seen()
    );

    let direct = transport("openai", Some(&solo)).await.unwrap();
    connect_ws_via(target, &direct).await.unwrap();
    assert_eq!(
        proxy.seen().len(),
        1,
        "direct handshake must not use the proxy"
    );
    assert_eq!(server.await.unwrap(), 2);

    // A required proxy that is down never yields a transport to dial with.
    assert!(transport("openai", Some(&strict)).await.is_err());
}

#[tokio::test]
async fn api_key_inference_uses_the_bare_provider_entry() {
    let _sandbox = AuthTestSandbox::new().unwrap();
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let proxy = Proxy::start().await;
    let dead = dead_proxy_url().await;
    let upstream = Upstream::start_as("text/event-stream", COMPLETED).await;
    let _env = Env::set(&[
        ("JCODE_OPENAI_API_BASE", &format!("{}/v1", upstream.url)),
        ("JCODE_OPENAI_TRANSPORT", "https"),
        ("JCODE_RUNTIME_PROVIDER", "openai-api"),
        ("OPENAI_API_KEY", "fixture-key"),
    ]);
    // An OAuth login is active, but it is not the credential in use.
    let login = account("login");
    let _login = ActiveAccount::select(&login);
    install_config(
        &[
            ("corp", proxy.url.as_str(), true),
            ("gone", dead.as_str(), true),
        ],
        &[("openai", "corp"), (&format!("openai:{login}"), "gone")],
    );
    let provider = OpenAIProvider::new(codex::load_api_key_credentials().unwrap());
    assert_eq!(provider.credential_mode(), OpenAICredentialMode::ApiKey);

    assert!(send(&provider).await);
    assert!(
        proxy.saw(&format!("POST {}/v1/responses ", upstream.url)),
        "proxy saw {:?}",
        proxy.seen()
    );
    assert!(served(&upstream) >= 1);
    assert_eq!(served(&upstream), posts(&proxy));
}
