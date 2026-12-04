use std::{process::Stdio, time::Duration};

use anyhow::{Context, Result, ensure};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    time::timeout,
};

fn worker(root: &tempfile::TempDir, gateway: &TcpListener, persist: bool) -> Result<Child> {
    let url = format!("http://{}", gateway.local_addr()?);
    let mut command = Command::new(env!("CARGO_BIN_EXE_jcode"));
    command
        .env_clear()
        .env("HOME", root.path())
        .env("JCODE_HOME", root.path().join("jcode"))
        .env("TMPDIR", root.path())
        .env("JCODE_TEST_SESSION", "1")
        .env("JCODE_NO_TELEMETRY", "1")
        .env("JCODE_API_KEY", "test-account-token")
        .current_dir(root.path())
        .args(["--no-update", "server", "exec-worker", "--connect", &url])
        .args(["--session", "test-session"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if persist {
        command.arg("--persist");
    }
    Ok(command.spawn()?)
}

async fn request(gateway: &TcpListener, path: &str) -> Result<(TcpStream, String)> {
    let mut stream = BufReader::new(gateway.accept().await?.0);
    let mut line = String::new();
    stream.read_line(&mut line).await?;
    ensure!(
        line.trim_end() == format!("POST {path} HTTP/1.1"),
        "{line:?}"
    );
    let mut headers = String::new();
    loop {
        line.clear();
        ensure!(stream.read_line(&mut line).await? > 0, "truncated headers");
        if line == "\r\n" {
            break;
        }
        headers.push_str(&line.to_ascii_lowercase());
    }
    if let Some(length) = headers
        .lines()
        .find_map(|h| h.strip_prefix("content-length: "))
    {
        stream.read_exact(&mut vec![0; length.parse()?]).await?;
    }
    Ok((stream.into_inner(), headers))
}

async fn exchange(gateway: &TcpListener, status: &str, body: &str) -> Result<()> {
    let (mut stream, _) = request(gateway, "/v1/auth/exchange").await?;
    stream
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await?;
    Ok(())
}

#[tokio::test]
async fn persistent_worker_retries_grant_exchange_and_connects() -> Result<()> {
    let root = tempfile::tempdir()?;
    let gateway = TcpListener::bind("127.0.0.1:0").await?;
    let child = worker(&root, &gateway, true)?;
    let recover = async {
        drop(request(&gateway, "/v1/auth/exchange").await?.0);
        exchange(&gateway, "503 Service Unavailable", "gateway offline").await?;
        exchange(
            &gateway,
            "200 OK",
            r#"{"tenant_id":"tenant","provider":"anthropic","grant":"test-grant","expires_in":3600}"#,
        )
        .await?;
        let (mut worker, headers) = request(&gateway, "/v1/sessions/test-session/worker").await?;
        ensure!(headers.contains("x-jcode-tenant-grant: test-grant\r\n"));
        worker
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: jcode-exec-worker\r\n\r\n")
            .await?;
        worker.shutdown().await?;
        tokio::io::copy(&mut worker, &mut tokio::io::sink()).await?;
        Ok::<_, anyhow::Error>(())
    };
    timeout(Duration::from_secs(40), async {
        tokio::select! {
            result = recover => result,
            output = child.wait_with_output() => {
                let output = output?;
                anyhow::bail!("persistent worker exited before gateway recovery ({}): {}",
                    output.status, String::from_utf8_lossy(&output.stderr));
            }
        }
    })
    .await
    .context("persistent worker did not connect after gateway recovery")?
}

async fn worker_exits_on_grant_error(persist: bool, status: &str) -> Result<()> {
    let root = tempfile::tempdir()?;
    let gateway = TcpListener::bind("127.0.0.1:0").await?;
    let child = worker(&root, &gateway, persist)?;
    let ((), output) = timeout(Duration::from_secs(20), async {
        tokio::try_join!(exchange(&gateway, status, "test grant error"), async {
            Ok(child.wait_with_output().await?)
        },)
    })
    .await
    .context("worker did not exit after grant error")??;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(!output.status.success(), "unexpected success: {stderr}");
    ensure!(
        stderr.contains(&format!(
            "auth exchange failed ({status}): test grant error"
        )),
        "{stderr}"
    );
    Ok(())
}

#[tokio::test]
async fn nonpersistent_worker_exits_on_unavailable_gateway() -> Result<()> {
    worker_exits_on_grant_error(false, "503 Service Unavailable").await
}

#[tokio::test]
async fn persistent_worker_exits_on_rejected_credentials() -> Result<()> {
    worker_exits_on_grant_error(true, "401 Unauthorized").await?;
    worker_exits_on_grant_error(true, "403 Forbidden").await
}

#[tokio::test]
async fn persistent_worker_exits_if_gateway_does_not_support_exchange() -> Result<()> {
    worker_exits_on_grant_error(true, "501 Not Implemented").await
}
