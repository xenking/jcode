#![cfg_attr(test, allow(clippy::items_after_test_module))]

pub use jcode_storage::*;
pub(crate) mod mcp_startup;

use anyhow::Result;
use serde::de::DeserializeOwned;
use std::path::Path;

#[cfg(any(test, feature = "test-support"))]
// This guard must see the developer home even when the test overlays HOME.
#[expect(
    clippy::disallowed_methods,
    reason = "protect the real home, not the overlay"
)]
pub(crate) fn real_jcode_home() -> Option<std::path::PathBuf> {
    dirs::home_dir().map(|home| home.join(".jcode"))
}

#[cfg(any(test, feature = "test-support"))]
fn same_path(left: &Path, right: &Path) -> bool {
    left == right
        || matches!(
            (left.canonicalize(), right.canonicalize()),
            (Ok(left), Ok(right)) if left == right
        )
}

/// Whether `path` is persistent state inside the developer's real `~/.jcode`.
///
/// Test temp homes are frequently created under `TMPDIR`, and jcode points
/// `TMPDIR` at `~/.jcode/scratch` during its own runs, so a path merely below
/// the real home is not proof of a leak. Only the state outside the temporary
/// directory is off limits.
#[cfg(any(test, feature = "test-support"))]
fn is_real_home_state(path: &Path) -> bool {
    let Some(real) = real_jcode_home() else {
        return false;
    };
    if !(same_path(path, &real) || path.starts_with(&real)) {
        return false;
    }
    if path.starts_with(std::env::temp_dir()) {
        return false;
    }
    #[cfg(unix)]
    if path.starts_with("/tmp") {
        return false;
    }
    true
}

/// Refuse a write inside the developer's real `~/.jcode` from a test build.
///
/// [`jcode_dir`] already refuses to resolve the real home, but a caller can
/// pass a path computed some other way (a literal, a stale snapshot path, an
/// explicit `save_snapshot_to`). This is the last gate before persisting.
#[allow(unused_variables)]
pub fn assert_not_real_home(path: &Path) {
    #[cfg(any(test, feature = "test-support"))]
    {
        if is_real_home_state(path) {
            // Unreachable in production: this entire gate is test-only. A
            // failed isolation invariant must stop before touching user state.
            panic!(
                "a test build is about to write {} inside the real jcode home: isolate JCODE_HOME instead of persisting there",
                path.display()
            );
        }
    }
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    jcode_storage::read_json_with_recovery_handler(path, |event| match event {
        jcode_storage::StorageRecoveryEvent::CorruptPrimary { path, error } => {
            crate::logging::warn(&format!(
                "Corrupt JSON at {}, trying backup: {}",
                path.display(),
                error
            ));
        }
        jcode_storage::StorageRecoveryEvent::RecoveredFromBackup { backup_path } => {
            crate::logging::info(&format!("Recovered from backup: {}", backup_path.display()));
        }
    })
}

#[cfg(any(test, feature = "test-support"))]
use std::sync::{Mutex, MutexGuard};

/// The process-wide lock for tests that mutate `JCODE_HOME`. It lives in
/// `jcode-core` so `env::set_var` can refuse an unlocked `JCODE_HOME` write.
#[cfg(any(test, feature = "test-support"))]
pub fn test_env_lock() -> &'static Mutex<()> {
    jcode_core::env::test_lock::mutex()
}

#[cfg(any(test, feature = "test-support"))]
pub fn lock_test_env() -> MutexGuard<'static, ()> {
    jcode_core::env::test_lock::lock()
}

/// Non-blocking [`lock_test_env`], for fixtures that only pin a default home when nobody else owns it.
#[cfg(any(test, feature = "test-support"))]
pub fn try_lock_test_env() -> Option<MutexGuard<'static, ()>> {
    jcode_core::env::test_lock::try_lock()
}

/// Makes sessions created while it lives behave like a user's, not a test run's.
///
/// A session created with `JCODE_TEST_SESSION` set is flagged as a test session
/// and skips persistence and cleanup paths that tests about saved versus
/// unsaved sessions exercise. Those tests must not inherit the flag from the
/// caller's shell. The caller must hold [`lock_test_env`] for its lifetime.
#[cfg(any(test, feature = "test-support"))]
pub struct RealSessionSemantics(Option<std::ffi::OsString>);

#[cfg(any(test, feature = "test-support"))]
impl RealSessionSemantics {
    pub fn pin() -> Self {
        let previous = jcode_env::var_os("JCODE_TEST_SESSION");
        crate::env::remove_var("JCODE_TEST_SESSION");
        Self(previous)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for RealSessionSemantics {
    fn drop(&mut self) {
        if let Some(previous) = self.0.take() {
            crate::env::set_var("JCODE_TEST_SESSION", previous);
        }
    }
}

#[cfg(test)]
mod tests;
