/// Re-run this test alone in a temporary home. A process-wide env lock protects
/// setters, but concurrent readers can still see deliberately corrupt data or
/// contribute unrelated sessions to tests that enumerate the whole home.
#[track_caller]
pub(crate) fn ran_in_child() -> bool {
    const CASE: &str = "JCODE_ISOLATED_HOME_CASE";
    let thread = std::thread::current();
    let name = thread.name().expect("libtest case name");
    if jcode_env::var(CASE).as_deref() == Ok(name) {
        return false;
    }
    let home = tempfile::tempdir().expect("test home");
    let output = jcode_env::command(std::env::current_exe().expect("test executable"))
        .args(["--exact", name, "--nocapture"])
        .env(CASE, name)
        .env("JCODE_HOME", home.path())
        .output()
        .expect("run isolated test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "{name} failed in isolation: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    true
}
