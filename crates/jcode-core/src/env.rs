use std::ffi::OsStr;

/// The one process-wide lock for tests that mutate `JCODE_HOME` (and the other
/// process environment variables their homes imply).
///
/// Owner tracking is what lets [`set_var`] refuse an unlocked `JCODE_HOME`
/// write: a test that swaps the home without holding the lock changes the home
/// of every other test thread under it, which showed up as OAuth locks that
/// were "busy" because they belonged to another test's home.
#[cfg(feature = "test-support")]
pub mod test_lock {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, MutexGuard, TryLockError};

    static LOCK: Mutex<()> = Mutex::new(());
    static OWNER: AtomicUsize = AtomicUsize::new(0);

    fn current_thread() -> usize {
        thread_local!(static ID: u8 = const { 0 });
        ID.with(|id| std::ptr::from_ref(id) as usize)
    }

    pub fn mutex() -> &'static Mutex<()> {
        &LOCK
    }

    pub fn lock() -> MutexGuard<'static, ()> {
        let guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        OWNER.store(current_thread(), Ordering::Relaxed);
        guard
    }

    pub fn try_lock() -> Option<MutexGuard<'static, ()>> {
        let guard = match LOCK.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        OWNER.store(current_thread(), Ordering::Relaxed);
        Some(guard)
    }

    /// `OWNER` is never cleared: a stale owner is harmless because the lock
    /// itself must also be held, and only the holder writes it.
    pub(super) fn held_by_current_thread() -> bool {
        OWNER.load(Ordering::Relaxed) == current_thread()
            && matches!(LOCK.try_lock(), Err(TryLockError::WouldBlock))
    }
}

/// Report mode until the unlocked writers are migrated: with
/// `JCODE_TEST_ENV_REPORT=<file>` every unlocked `JCODE_HOME` write appends the
/// test's thread name to that file, and `JCODE_TEST_ENV_STRICT=1` makes it panic.
/// Flip the default to strict when the report is empty.
#[cfg(feature = "test-support")]
fn require_test_lock(key: &OsStr) {
    // A restore running in `Drop` while a failed test unwinds must not abort the binary.
    if key != "JCODE_HOME" || std::thread::panicking() || test_lock::held_by_current_thread() {
        return;
    }
    let who = std::thread::current()
        .name()
        .unwrap_or("<unnamed>")
        .to_owned();
    if std::env::var_os("JCODE_TEST_ENV_STRICT").is_some() {
        panic!(
            "JCODE_HOME changed without holding the test env lock in {who}; hold \
             `jcode_base::storage::lock_test_env()` for the whole test so concurrent tests keep their own home"
        );
    }
    if let Some(report) = std::env::var_os("JCODE_TEST_ENV_REPORT")
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(report)
    {
        use std::io::Write;
        let _ = writeln!(file, "{who}");
    }
}

/// Mutate the process environment for jcode runtime configuration.
///
/// Rust 2024 makes environment mutation unsafe because it can race with
/// concurrent environment access in foreign code. jcode intentionally mutates
/// process-local env vars to coordinate provider/runtime bootstrap before or
/// during task execution. We centralize that unsafety here so call sites remain
/// auditable.
pub fn set_var<K, V>(key: K, value: V)
where
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    #[cfg(feature = "test-support")]
    require_test_lock(key.as_ref());
    // SAFETY: jcode treats these mutations as process-global configuration.
    // They are a pre-existing design choice used throughout startup, auth,
    // provider bootstrap, tests, and self-dev flows. Centralizing the unsafe
    // operation here makes the Rust 2024 requirement explicit without
    // scattering unsafe blocks across hundreds of call sites.
    unsafe {
        std::env::set_var(key, value);
    }
}

/// Remove a process environment variable used by jcode runtime configuration.
pub fn remove_var<K>(key: K)
where
    K: AsRef<OsStr>,
{
    #[cfg(feature = "test-support")]
    require_test_lock(key.as_ref());
    // SAFETY: see `set_var` above; this is the corresponding centralized
    // removal operation for the same process-global configuration surface.
    unsafe {
        std::env::remove_var(key);
    }
}
