#![cfg(unix)]

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::process::Stdio;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

#[test]
fn harness_gateway_serves_versioned_frames_on_a_private_daemon() -> anyhow::Result<()> {
    let _test_env = jcode::storage::lock_test_env();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(exercise_gateway())
}

async fn round_trip(
    ws: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
    frame: Value,
    expected: &str,
) -> anyhow::Result<Value> {
    ws.send(Message::Text(frame.to_string())).await?;
    while let Some(message) = ws.next().await.transpose()? {
        match message {
            Message::Text(text) => {
                let reply: Value = serde_json::from_str(&text)?;
                if reply.get("reply_to").is_none() {
                    continue; // Session updates can arrive before an attached client's reply.
                }
                assert_eq!(reply["reply_to"], frame["id"]);
                assert_eq!(reply["v"], 1);
                assert_eq!(reply["ev"], expected, "unexpected bridge reply: {reply}");
                return Ok(reply);
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            other => anyhow::bail!("expected {expected}, got {other:?}"),
        }
    }
    anyhow::bail!("gateway closed before {expected}")
}

async fn exercise_gateway() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let data = root.path().join("data");
    std::fs::create_dir(&home)?;
    std::fs::create_dir(&data)?;
    let socket = root.path().join("app.sock");
    let reservation = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = reservation.local_addr()?;
    std::fs::write(
        data.join("config.toml"),
        format!(
            "[gateway]\nharness_enabled = true\nport = {}\nbind_addr = '127.0.0.1'\n",
            addr.port()
        ) + "[routing]\nmode = 'auto'\n[[routing.accounts]]\nid = 'opencode-go:second'\nkind = 'subscription'\non_limit = 'ask'\n",
    )?;

    let command = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_jcode"));
        command
            .env_clear()
            .current_dir(root.path())
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("JCODE_HOME", &data)
            .env("JCODE_RUNTIME_DIR", root.path())
            .env("TMPDIR", root.path())
            .env("JCODE_TEST_SESSION", "1")
            .env("JCODE_NO_MENUBAR", "1")
            .env("JCODE_TELEMETRY", "off")
            .env("JCODE_GATEWAY_ENABLED", "1")
            .env("OPENAI_COMPAT_API_KEY", "synthetic-gateway-key")
            .env("JCODE_OPENAI_COMPAT_API_BASE", "http://127.0.0.1:1/v1")
            .env("JCODE_OPENAI_COMPAT_DEFAULT_MODEL", "fake-model")
            .args(["--no-update", "--no-selfdev", "--socket"])
            .arg(&socket)
            .kill_on_drop(true);
        command
    };
    let invite = tokio::time::timeout(
        Duration::from_secs(20),
        command().args(["pair", "--harness"]).output(),
    )
    .await??;
    let stderr = String::from_utf8(invite.stderr)?;
    anyhow::ensure!(invite.status.success(), "pair failed: {stderr}");
    let code = stderr
        .lines()
        .find_map(|line| {
            line.strip_prefix("Desktop pairing code: ")?
                .split_whitespace()
                .next()
        })
        .ok_or_else(|| anyhow::anyhow!("pair did not produce a harness invite"))?;

    let log = std::fs::File::create(root.path().join("serve.log"))?;
    drop(reservation);
    let mut daemon = command()
        .args([
            "--provider",
            "openai-compatible",
            "--model",
            "fake-model",
            "serve",
        ])
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()?;
    let result = tokio::time::timeout(Duration::from_secs(20), async {
        while tokio::net::TcpStream::connect(addr).await.is_err() {
            if let Some(status) = daemon.try_wait()? {
                anyhow::bail!("serve exited before binding the gateway: {status}");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let paired: Value = reqwest::Client::builder()
            .no_proxy()
            .build()?
            .post(format!("http://{addr}/pair"))
            .json(&json!({"code": code, "scope": "harness", "device_id": "gateway-test", "device_name": "Harness test"}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let token = paired["token"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("gateway did not return a paired token"))?;
        let mut request = format!("ws://{addr}/harness/v1").into_client_request()?;
        request.headers_mut().insert("Authorization", format!("Bearer {token}").parse()?);
        let (mut ws, _) = tokio_tungstenite::connect_async(request).await?;

        for (request, expected) in [
            (json!({"v": 1, "id": 1, "req": "hello", "min_version": 1, "max_version": 1, "client": "gateway-test"}), "hello_ok"),
            (json!({"v": 1, "id": 2, "req": "ping"}), "pong"),
        ] {
            let reply = round_trip(&mut ws, request, expected).await?;
            if expected == "hello_ok" {
                assert_eq!(reply["version"], 1);
            }
        }
        let view = round_trip(&mut ws, json!({"v":1,"id":3,"req":"get_routing_view"}), "routing_view").await?;
        assert_eq!(view["view"]["accounts"][0]["id"], "opencode-go:second");
        let attached = round_trip(&mut ws, json!({"v":1,"id":4,"req":"create_session","working_dir":root.path()}), "attached").await?;
        let session_id = attached["session"]["session_id"].as_str().unwrap();
        for (id, action) in [(5, json!({"action":"pin","account":"opencode-go:second"})), (6, json!({"action":"status"}))] {
            let status = round_trip(&mut ws, json!({"v":1,"id":id,"req":"routing_intent","session_id":session_id,"action":action}), "routing_status").await?;
            assert!(status["text"].as_str().unwrap().contains("opencode-go:second"));
        }
        ws.close(None).await?;
        Ok(())
    })
    .await;
    if daemon.try_wait()?.is_none() {
        daemon.kill().await?;
    }
    result
        .map_err(anyhow::Error::from)
        .and_then(|result| result)
        .map_err(|error| {
            let log = std::fs::read_to_string(root.path().join("serve.log")).unwrap_or_default();
            error.context(format!("private harness gateway failed\n{log}"))
        })
}
