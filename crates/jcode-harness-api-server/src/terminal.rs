//! A terminal belongs to a single ticket-authenticated bridge, never to the session registry.
use super::{ApiEvent, ErrorCode, ServerFrame, translate::BridgeState};
use base64::{Engine, engine::general_purpose::STANDARD};
use jcode_harness_api::terminal::{MAX_INPUT, MAX_OUTPUT, Operation, Reply};
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize};
use serde_json::Value;
use std::io::{ErrorKind, Read, Write};
use std::path::PathBuf;
use tokio::sync::{Semaphore, SemaphorePermit};

static SLOTS: Semaphore = Semaphore::const_new(8);

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct Connection {
    active: Option<Shell>,
    generation: u32,
}

impl Connection {
    // A stalled client must not hold a process indefinitely, even if the socket stays open.
    pub(super) fn deadline(&self) -> Option<tokio::time::Instant> {
        self.active
            .as_ref()
            .map(|_| tokio::time::Instant::now() + std::time::Duration::from_secs(120))
    }

    pub(super) fn close(&mut self) {
        self.active = None;
    }

    pub(super) async fn handle(&mut self, request: Value, state: &BridgeState) -> ServerFrame {
        let id = request["id"].as_u64().unwrap_or(0);
        let error = |message: &str| {
            ServerFrame::reply(
                id,
                ApiEvent::Error {
                    code: ErrorCode::InvalidRequest,
                    message: message.into(),
                },
            )
        };
        let session = request["session_id"].as_str().unwrap_or("");
        let Some(directory) = state.terminal_directory(session) else {
            return error("Terminal requires the attached session and its working directory");
        };
        let operation = &request["operation"];
        if operation["data"]
            .as_str()
            .is_some_and(|s| s.len() > MAX_INPUT.div_ceil(3) * 4)
        {
            return error("Terminal input exceeds 4096 bytes");
        }
        let Ok(op) = serde_json::from_value(operation.clone()) else {
            return error("Invalid terminal operation");
        };
        match self.run(session, directory, op).await {
            Ok(result) => ServerFrame::reply(
                id,
                ApiEvent::Terminal {
                    session_id: session.into(),
                    result,
                },
            ),
            Err(message) => error(message),
        }
    }

    async fn run(
        &mut self,
        session: &str,
        directory: &str,
        op: Operation,
    ) -> Result<Reply, &'static str> {
        let result = match op {
            Operation::Open { cols, rows } => {
                if self.active.is_some() {
                    return Err("Terminal already open");
                }
                let size = size(cols, rows)?;
                let permit = SLOTS.try_acquire().map_err(|_| "Terminal limit reached")?;
                let directory = PathBuf::from(directory);
                if !directory.is_absolute() {
                    return Err("No absolute project directory");
                }
                let id = self
                    .generation
                    .checked_add(1)
                    .ok_or("Terminal ID exhausted")?;
                let session = session.to_owned();
                let shell = tokio::task::spawn_blocking(move || {
                    Shell::open(session, directory, size, permit)
                })
                .await
                .ok()
                .and_then(Result::ok)
                .ok_or("Could not open terminal")?;
                self.generation = id;
                self.active = Some(shell);
                return Ok(Reply::Opened { id });
            }
            Operation::Close { id } => {
                self.shell(session, id)?;
                self.close();
                return Ok(Reply::Closed);
            }
            Operation::Read { id } => self.shell(session, id)?.read(),
            Operation::Input { id, data } => {
                let input = STANDARD
                    .decode(data)
                    .map_err(|_| "Invalid terminal input")?;
                if input.is_empty() || input.len() > MAX_INPUT {
                    return Err("Invalid input size");
                }
                self.shell(session, id)?.write(&input)
            }
            Operation::Resize { id, cols, rows } => {
                self.shell(session, id)?.resize(size(cols, rows)?)
            }
        };
        if matches!(result, Ok(Reply::Closed) | Err(_)) {
            self.close();
        }
        result.map_err(|_| "Terminal I/O failed")
    }

    fn shell(&mut self, session: &str, id: u32) -> Result<&mut Shell, &'static str> {
        self.active
            .as_mut()
            .filter(|shell| id == self.generation && shell.attached_to(session))
            .ok_or("Terminal is not open on this connection")
    }
}

fn size(cols: u16, rows: u16) -> Result<PtySize, &'static str> {
    if !(2..=400).contains(&cols) || !(2..=160).contains(&rows) {
        return Err("Invalid terminal dimensions");
    }
    Ok(PtySize {
        cols,
        rows,
        pixel_width: 0,
        pixel_height: 0,
    })
}

struct Shell {
    session: String,
    master: Box<dyn MasterPty + Send>,
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
    child: Option<Box<dyn Child + Send + Sync>>,
    permit: Option<SemaphorePermit<'static>>,
}

impl Shell {
    fn open(
        session: String,
        directory: PathBuf,
        size: PtySize,
        permit: SemaphorePermit<'static>,
    ) -> anyhow::Result<Self> {
        let directory = directory.canonicalize()?;
        anyhow::ensure!(directory.is_dir(), "Not a directory");
        let pair = portable_pty::native_pty_system().openpty(size)?;
        let master = pair.master;
        let fd = master
            .as_raw_fd()
            .ok_or_else(|| anyhow::anyhow!("No PTY descriptor"))?;
        let flags = OFlag::from_bits_truncate(fcntl(fd, FcntlArg::F_GETFL)?);
        fcntl(fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
        let reader = master.try_clone_reader()?;
        let writer = master.take_writer()?;
        let mut command = CommandBuilder::new("/bin/sh");
        command.arg("-i");
        command.env_clear();
        command.env("TERM", "xterm-256color");
        command.env("PATH", "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin");
        for key in ["HOME", "USER", "LANG", "LC_CTYPE", "TMPDIR"] {
            if let Some(value) = jcode_env::var_os(key) {
                command.env(key, value);
            }
        }
        command.cwd(directory);
        let child = pair.slave.spawn_command(command)?;
        Ok(Self {
            session,
            master,
            reader,
            writer,
            child: Some(child),
            permit: Some(permit),
        })
    }

    fn attached_to(&self, session: &str) -> bool {
        self.session == session
    }

    fn resize(&self, dimensions: PtySize) -> std::io::Result<Reply> {
        self.master
            .resize(dimensions)
            .map_err(std::io::Error::other)?;
        Ok(Reply::Resized)
    }

    fn read(&mut self) -> std::io::Result<Reply> {
        let mut buffer = [0; MAX_OUTPUT];
        match self.reader.read(&mut buffer) {
            Ok(0) => Ok(Reply::Closed),
            Ok(n) => Ok(Reply::Output {
                data: STANDARD.encode(&buffer[..n]),
            }),
            Err(err) if err.kind() == ErrorKind::WouldBlock => Ok(Reply::Output {
                data: String::new(),
            }),
            Err(err) => Err(err),
        }
    }

    fn write(&mut self, input: &[u8]) -> std::io::Result<Reply> {
        match self.writer.write(input) {
            Ok(bytes) => Ok(Reply::Written { bytes }),
            Err(err) if err.kind() == ErrorKind::WouldBlock => Ok(Reply::Written { bytes: 0 }),
            Err(err) => Err(err),
        }
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let permit = self.permit.take();
        if let Some(pid) = self.master.process_group_leader().filter(|pid| *pid > 1) {
            let _ = killpg(Pid::from_raw(pid), Signal::SIGHUP);
        }
        // portable-pty waits for the child on kill. Never do that on the socket task.
        tokio::task::spawn_blocking(move || {
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
                let _ = child.wait();
            }
            drop(permit);
        });
    }
}
