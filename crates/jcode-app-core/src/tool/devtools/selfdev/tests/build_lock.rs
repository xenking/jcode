use super::super::build_lock::BuildLockGuard;
use super::EnvVarGuard;

#[test]
fn build_lock_serializes_waiters_and_can_be_reacquired() {
    let _env_lock = crate::storage::lock_test_env();
    let temp = tempfile::tempdir().expect("temp jcode home");
    let _home = EnvVarGuard::set("JCODE_HOME", temp.path());
    let scope = format!("lock-drop-{}", std::process::id());
    let path = BuildLockGuard::path_for_scope(&scope).expect("lock path");

    let first = BuildLockGuard::try_acquire(&scope)
        .expect("first lock attempt")
        .expect("first lock acquired");
    assert!(path.exists(), "lock file should exist while held");
    let waiter = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    assert!(BuildLockGuard::try_acquire(&scope).unwrap().is_none());
    drop(first);
    waiter.try_lock().expect("waiter acquired original file");
    assert!(BuildLockGuard::try_acquire(&scope).unwrap().is_none());
    drop(waiter);

    let second = BuildLockGuard::try_acquire(&scope)
        .expect("second lock attempt")
        .expect("lock should be reacquirable after drop");
    drop(second);
    assert!(path.exists());
}
