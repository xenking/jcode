use std::io;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Child;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, timeout_at};

#[cfg(windows)]
#[path = "windows_job.rs"]
mod group;
#[cfg(unix)]
#[path = "unix_group.rs"]
mod group;

const MAX_HOOKS: usize = 8;
const MAX_OBSERVERS: usize = 4;
const OBSERVER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
static HOOK_SLOTS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(MAX_HOOKS)));
static OBSERVER_SLOTS: Semaphore = Semaphore::const_new(MAX_OBSERVERS);
static DROPPED: AtomicU64 = AtomicU64::new(0);

fn observer_runtime() -> io::Result<&'static tokio::runtime::Runtime> {
    static RUNTIME: LazyLock<io::Result<tokio::runtime::Runtime>> = LazyLock::new(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("jcode-observer-hook")
            .enable_all()
            .build()
    });
    RUNTIME
        .as_ref()
        .map_err(|error| io::Error::new(error.kind(), error.to_string()))
}

pub(super) fn dispatch(mut command: Command, event: &'static str, line: String) {
    let (Ok(observer), Ok(slot)) = (
        OBSERVER_SLOTS.try_acquire(),
        HOOK_SLOTS.clone().try_acquire_owned(),
    ) else {
        let total = DROPPED.fetch_add(1, Ordering::Relaxed) + 1;
        if total.is_power_of_two() {
            crate::logging::warn(&format!(
                "Observer hook '{event}' at capacity; dropped {total} observer commands in this process"
            ));
        }
        return;
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let deadline = Instant::now() + OBSERVER_TIMEOUT;
    match observer_runtime() {
        Ok(runtime) => {
            runtime.spawn(async move {
                let _observer = observer;
                if let Err(error) = run(command, None, deadline, slot).await {
                    crate::logging::warn(&format!(
                        "Observer hook '{event}' command '{line}' failed: {error}"
                    ));
                }
            });
        }
        Err(error) => crate::logging::warn(&format!(
            "Observer hook '{event}' could not be scheduled: {error}"
        )),
    }
}

pub(super) async fn capture(
    mut command: Command,
    input: &str,
    timeout: Duration,
    capture_stderr: bool,
) -> io::Result<Output> {
    let deadline = Instant::now() + timeout;
    let slot = timeout_at(deadline, HOOK_SLOTS.clone().acquire_owned())
        .await
        .map_err(|_| timed_out())?
        .map_err(io::Error::other)?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(if capture_stderr {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    run(command, Some(input), deadline, slot).await
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "hook deadline expired")
}

async fn read_pipe(pipe: Option<impl AsyncRead + Unpin>) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(pipe) = pipe {
        pipe.take((MAX_OUTPUT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() > MAX_OUTPUT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "hook output exceeded 1 MiB",
            ));
        }
    }
    Ok(bytes)
}

async fn run(
    command: Command,
    input: Option<&str>,
    deadline: Instant,
    slot: OwnedSemaphorePermit,
) -> io::Result<Output> {
    if Instant::now() >= deadline {
        return Err(timed_out());
    }
    let (mut child, mut group) = group::ProcessGroup::spawn(command)?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let result = timeout_at(deadline, async {
        tokio::try_join!(
            async {
                if let (Some(mut stdin), Some(input)) = (stdin, input)
                    && let Err(error) = stdin.write_all(input.as_bytes()).await
                    && error.kind() != io::ErrorKind::BrokenPipe
                {
                    return Err(error);
                }
                Ok(())
            },
            group.wait(&mut child),
            read_pipe(stdout),
            read_pipe(stderr),
        )
    })
    .await;
    match result {
        Ok(Ok(((), status, stdout, stderr))) => Ok(Output {
            status,
            stdout,
            stderr,
        }),
        Ok(Err(error)) => Err(cleanup(group, child, slot, error)),
        Err(_) => Err(cleanup(group, child, slot, timed_out())),
    }
}

fn cleanup(
    group: group::ProcessGroup,
    child: Child,
    slot: OwnedSemaphorePermit,
    error: io::Error,
) -> io::Error {
    // Kill before reaping. A slow kernel must not extend the caller's deadline
    // or free the slot while the leader still needs reaping.
    drop(group);
    tokio::spawn(reap(child, slot));
    error
}

async fn reap(mut child: Child, _slot: OwnedSemaphorePermit) {
    if let Err(error) = child.wait().await {
        crate::logging::warn(&format!("Could not reap hook leader: {error}"));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn deadline_kills_the_running_hook_and_its_sleeping_child() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = Command::new("/bin/sh");
        command.current_dir(dir.path()).args([
            "-c",
            "/bin/sleep 30 & printf '%s %s\n' \"$$\" \"$!\" > pids; wait",
        ]);
        let error = capture(command, "", Duration::from_millis(500), false)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let pids = std::fs::read_to_string(dir.path().join("pids")).unwrap();
        for pid in pids.split_whitespace().map(|pid| pid.parse().unwrap()) {
            let mut alive = true;
            for _ in 0..100 {
                alive = crate::platform::is_process_running(pid);
                if !alive {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(!alive, "hook process {pid} survived the deadline");
        }
    }

    #[test]
    fn observer_overflow_is_counted_and_not_started_after_slots_free() {
        let _guard = crate::storage::lock_test_env();
        let dir = tempfile::tempdir().unwrap();
        let wait = |condition: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while !condition() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        wait(&|| OBSERVER_SLOTS.available_permits() == MAX_OBSERVERS);
        let dropped_before = DROPPED.load(Ordering::Relaxed);
        for index in 0..MAX_OBSERVERS + 3 {
            let mut command = Command::new("/bin/sh");
            command.current_dir(dir.path()).args([
                "-c",
                "printf '%s\n' \"$1\" >> started; while [ ! -e release ]; do /bin/sleep 0.05; done",
                "hook",
                &index.to_string(),
            ]);
            dispatch(command, "test", "test hook".into());
        }
        let started = || {
            std::fs::read_to_string(dir.path().join("started"))
                .unwrap_or_default()
                .lines()
                .count()
        };
        wait(&|| started() >= MAX_OBSERVERS);
        std::fs::write(dir.path().join("release"), "").unwrap();
        wait(&|| OBSERVER_SLOTS.available_permits() == MAX_OBSERVERS);
        assert_eq!(started(), MAX_OBSERVERS);
        assert_eq!(DROPPED.load(Ordering::Relaxed) - dropped_before, 3);
    }
}
