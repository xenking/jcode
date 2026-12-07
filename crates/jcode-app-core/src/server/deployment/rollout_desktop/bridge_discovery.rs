use super::{
    INSPECTION_ATTEMPTS, bsd_process_info, bsd_start_time, executable_of, process_exists,
    process_has_user_environment,
};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Clone, Copy)]
pub(super) enum Generation {
    Gone,
    Zombie(SystemTime),
    Live(SystemTime),
}

fn observe_generation(pid: u32) -> Result<Generation> {
    match bsd_process_info(pid, true) {
        Ok(info) if info.pbi_status == libc::SZOMB => Ok(Generation::Zombie(bsd_start_time(&info))),
        Ok(info) => Ok(Generation::Live(bsd_start_time(&info))),
        Err(_) if !process_exists(pid) => Ok(Generation::Gone),
        Err(error) => Err(error),
    }
}

pub(super) fn discover_identity(
    pid: u32,
    home: &Path,
    runtime: &Path,
) -> Result<Option<(SystemTime, PathBuf)>> {
    discover_identity_with(
        pid,
        || observe_generation(pid),
        || {
            if !process_has_user_environment(pid, home, runtime)? {
                return Ok(None);
            }
            executable_of(pid)
                .with_context(|| format!("cannot inspect bridge {pid} executable"))
                .map(Some)
        },
        std::thread::sleep,
    )
}

pub(super) fn discover_identity_with(
    pid: u32,
    mut observe: impl FnMut() -> Result<Generation>,
    mut inspect: impl FnMut() -> Result<Option<PathBuf>>,
    mut wait: impl FnMut(Duration),
) -> Result<Option<(SystemTime, PathBuf)>> {
    enum Check {
        Gone,
        Live(SystemTime),
        Unreadable(anyhow::Error),
    }

    let mut expected = None;
    let mut had_unreadable_initial_generation = false;
    let mut check = || -> Result<Check> {
        let (observed, live) = match observe() {
            Ok(Generation::Gone) => return Ok(Check::Gone),
            Ok(Generation::Zombie(start)) => (start, false),
            Ok(Generation::Live(start)) => (start, true),
            Err(error) => {
                had_unreadable_initial_generation |= expected.is_none();
                return Ok(Check::Unreadable(error));
            }
        };
        anyhow::ensure!(
            expected.is_none_or(|expected| expected == observed),
            "bridge process {pid} identity changed since discovery"
        );
        if !live {
            return Ok(Check::Gone);
        }
        // A newly readable live PID may have replaced the unidentifiable row.
        anyhow::ensure!(
            !had_unreadable_initial_generation,
            "cannot confirm bridge process {pid} identity after an unreadable census generation"
        );
        expected = Some(observed);
        Ok(Check::Live(observed))
    };
    // Check failures carry a typed distinction: only unreadable observations
    // should be retried; contradictory observations are hard failures.
    for attempt in 1..=INSPECTION_ATTEMPTS {
        let attempt_result = match check()? {
            Check::Gone => return Ok(None),
            Check::Live(start) => {
                let inspected = inspect();
                match check()? {
                    Check::Gone => return Ok(None),
                    Check::Live(_) => match inspected {
                        Ok(executable) => {
                            return Ok(executable.map(|executable| (start, executable)));
                        }
                        Err(error) => error,
                    },
                    Check::Unreadable(error) => error,
                }
            }
            Check::Unreadable(error) => error,
        };
        if attempt == INSPECTION_ATTEMPTS {
            return Err(attempt_result);
        }
        wait(Duration::from_millis(200));
    }
    unreachable!()
}
