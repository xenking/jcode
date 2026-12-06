//! Process-wide retry deadline for memory judges. Real credential changes clear it.
use std::sync::Mutex;
use std::time::{Duration, Instant};

const TRANSIENT_FAILURE_BACKOFF: Duration = Duration::from_secs(30);
static FAILURE_BACKOFF_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

pub(crate) fn failure_backoff_active() -> bool {
    let Ok(mut guard) = FAILURE_BACKOFF_UNTIL.lock() else {
        return false;
    };
    match *guard {
        Some(until) if until > Instant::now() => true,
        Some(_) => {
            *guard = None;
            false
        }
        None => false,
    }
}

pub(crate) fn record_failure_backoff() {
    if let Ok(mut guard) = FAILURE_BACKOFF_UNTIL.lock() {
        let candidate = Instant::now() + TRANSIENT_FAILURE_BACKOFF;
        if match *guard {
            Some(existing) => existing < candidate,
            None => true,
        } {
            *guard = Some(candidate);
        }
    }
}

/// Clear the process-wide judge circuit breaker after real auth state changes.
pub(crate) fn clear_failure_backoff() {
    if let Ok(mut guard) = FAILURE_BACKOFF_UNTIL.lock() {
        *guard = None;
    }
}
