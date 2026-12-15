use anyhow::{Context, Result};
use jcode_sdk::{ConnectOptions, JcodeClient, Transport};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CLIENT_NAME: &str = concat!("jcode-mcp-bridge/", env!("CARGO_PKG_VERSION"));
const STDERR_LIMIT: usize = 8 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Factory for short-lived Jcode harness API connections.
/// Abstracted behind a trait so unit tests can plug in deterministic fake harnesses.
pub trait ClientConnector: Send + Sync {
    fn connect(&self) -> Result<JcodeClient>;
}

/// Connects to the local Jcode runtime either via `JCODE_API_SOCKET` (when
/// explicitly set) or by spawning `<jcode-bin> --no-update api-bridge --stdio`.
#[derive(Debug, Clone)]
pub struct LocalJcodeConnector {
    jcode_bin: PathBuf,
}

impl LocalJcodeConnector {
    pub fn new(jcode_bin: PathBuf) -> Self {
        Self { jcode_bin }
    }
}

impl ClientConnector for LocalJcodeConnector {
    fn connect(&self) -> Result<JcodeClient> {
        let mut options = ConnectOptions {
            socket_path: None,
            client_name: CLIENT_NAME.to_string(),
            request_timeout: Some(REQUEST_TIMEOUT),
            ensure_runtime: false,
            supports_inline_html: false,
            supports_user_response: false,
            supports_applets: false,
        };

        if let Some(sock) = jcode_env::var_os("JCODE_API_SOCKET").filter(|v| !v.is_empty()) {
            let path = PathBuf::from(sock);
            options.socket_path = Some(path.clone());
            return JcodeClient::connect(options).with_context(|| {
                format!("failed to connect to JCODE_API_SOCKET {}", path.display())
            });
        }

        let transport = StdioBridgeTransport::spawn(&self.jcode_bin)?;
        let process = Arc::clone(&transport.process);
        JcodeClient::connect_with(Box::new(transport), options).map_err(|err| {
            process.shutdown();
            let diag = process.stderr_tail();
            if diag.is_empty() {
                anyhow::anyhow!("failed to connect via jcode api-bridge --stdio: {err}")
            } else {
                anyhow::anyhow!(
                    "failed to connect via jcode api-bridge --stdio: {err} (stderr: {diag})"
                )
            }
        })
    }
}

struct BridgeProcess {
    child: Mutex<Option<Child>>,
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl BridgeProcess {
    fn shutdown(&self) {
        if let Ok(mut slot) = self.child.lock()
            && let Some(mut child) = slot.take()
        {
            if let Err(err) = child.kill()
                && err.kind() != std::io::ErrorKind::InvalidInput
            {
                eprintln!("jcode-mcp-bridge: failed to kill bridge child: {err}");
            }
            if let Err(err) = child.wait() {
                eprintln!("jcode-mcp-bridge: failed to wait on bridge child: {err}");
            }
        }
    }

    fn stderr_tail(&self) -> String {
        let guard = match self.stderr.lock() {
            Ok(buf) => buf,
            Err(poisoned) => poisoned.into_inner(),
        };
        String::from_utf8_lossy(&guard).trim().to_string()
    }
}

impl Drop for BridgeProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct StdioBridgeTransport {
    process: Arc<BridgeProcess>,
    stdout: ChildStdout,
    stdin: ChildStdin,
}

impl StdioBridgeTransport {
    fn spawn(jcode_bin: &PathBuf) -> Result<Self> {
        let mut child = Command::new(jcode_bin)
            .args(["--no-update", "api-bridge", "--stdio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| {
                format!(
                    "failed to spawn '{} --no-update api-bridge --stdio'",
                    jcode_bin.display()
                )
            })?;

        let stdin = child
            .stdin
            .take()
            .context("missing stdin pipe on jcode api-bridge child")?;
        let stdout = child
            .stdout
            .take()
            .context("missing stdout pipe on jcode api-bridge child")?;
        let stderr_pipe = child.stderr.take();
        let stderr = Arc::new(Mutex::new(Vec::new()));

        if let Some(mut pipe) = stderr_pipe {
            let sink = Arc::clone(&stderr);
            std::thread::spawn(move || {
                let mut buf = [0u8; 1024];
                loop {
                    match pipe.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if let Ok(mut guard) = sink.lock() {
                                guard.extend_from_slice(&buf[..n]);
                                if guard.len() > STDERR_LIMIT {
                                    let excess = guard.len() - STDERR_LIMIT;
                                    guard.drain(..excess);
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            });
        }

        let process = Arc::new(BridgeProcess {
            child: Mutex::new(Some(child)),
            stderr,
        });

        Ok(Self {
            process,
            stdout,
            stdin,
        })
    }
}

impl Transport for StdioBridgeTransport {
    fn shutdown_handle(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let process = Arc::clone(&self.process);
        Some(Arc::new(move || process.shutdown()))
    }

    fn split(
        self: Box<Self>,
    ) -> jcode_sdk::Result<(Box<dyn BufRead + Send>, Box<dyn Write + Send>)> {
        let Self { stdout, stdin, .. } = *self;
        Ok((Box::new(BufReader::new(stdout)), Box::new(stdin)))
    }
}
