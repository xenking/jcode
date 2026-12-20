use super::*;
use std::process::{Command, Stdio};

#[test]
fn test_own_process_not_reading_stdin() {
    let pid = std::process::id();
    let state = is_waiting_for_stdin(pid);
    assert_ne!(state, StdinState::Reading);
}

#[test]
fn test_nonexistent_pid() {
    let state = is_waiting_for_stdin(u32::MAX);
    assert_ne!(state, StdinState::Reading);
}

#[cfg(target_os = "linux")]
#[test]
fn test_blocked_process_detected() {
    let mut child = jcode_env::command("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("failed to spawn cat");

    let pid = child.id();
    std::thread::sleep(std::time::Duration::from_millis(200));

    let state = linux::check_process_tree(pid);

    child.kill().ok();
    child.wait().ok();

    assert_eq!(
        state,
        StdinState::Reading,
        "cat should be waiting for stdin"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn test_running_process_not_reading() {
    let mut child = jcode_env::command("sleep")
        .arg("10")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .expect("failed to spawn sleep");

    let pid = child.id();
    std::thread::sleep(std::time::Duration::from_millis(100));

    let state = linux::check(pid);

    child.kill().ok();
    child.wait().ok();

    assert_eq!(
        state,
        StdinState::NotReading,
        "sleep should not be reading stdin"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn test_child_process_tree_detection() {
    // bash -c "cat" spawns bash which spawns cat - cat is the one reading stdin
    let mut child = jcode_env::command("bash")
        .arg("-c")
        .arg("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("failed to spawn bash");

    let pid = child.id();
    std::thread::sleep(std::time::Duration::from_millis(300));

    // The bash process itself may not be reading, but its child (cat) should be
    let state = linux::check_process_tree(pid);

    child.kill().ok();
    child.wait().ok();

    assert_eq!(
        state,
        StdinState::Reading,
        "child cat should be detected via process tree"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn test_process_that_reads_then_exits() {
    use std::io::Write;

    let mut child = jcode_env::command("head")
        .arg("-n1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("failed to spawn head");

    let pid = child.id();
    std::thread::sleep(std::time::Duration::from_millis(200));

    let state_before = linux::check(pid);

    if let Some(ref mut stdin) = child.stdin {
        stdin.write_all(b"hello\n").ok();
        stdin.flush().ok();
    }

    let status = child.wait().expect("failed to wait");

    let state_after = is_waiting_for_stdin(pid);

    assert_eq!(
        state_before,
        StdinState::Reading,
        "head should be reading before input"
    );
    assert_ne!(
        state_after,
        StdinState::Reading,
        "head should not be reading after exit"
    );
    assert!(status.success(), "head should exit successfully");
}

#[cfg(target_os = "linux")]
#[test]
fn test_process_with_closed_stdin_not_reading() {
    let mut child = jcode_env::command("cat")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .expect("failed to spawn cat");

    let pid = child.id();
    std::thread::sleep(std::time::Duration::from_millis(200));

    let state = is_waiting_for_stdin(pid);

    child.kill().ok();
    child.wait().ok();

    assert_ne!(state, StdinState::Reading);
}

#[cfg(target_os = "linux")]
#[test]
fn test_multiple_sequential_reads() {
    use std::io::Write;

    let mut child = jcode_env::command("head")
        .arg("-n2")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("failed to spawn head");

    let pid = child.id();
    std::thread::sleep(std::time::Duration::from_millis(200));

    let state1 = linux::check(pid);
    assert_eq!(
        state1,
        StdinState::Reading,
        "should be waiting for first line"
    );

    if let Some(ref mut stdin) = child.stdin {
        stdin.write_all(b"line1\n").ok();
        stdin.flush().ok();
    }
    std::thread::sleep(std::time::Duration::from_millis(100));

    let state2 = linux::check(pid);
    assert_eq!(
        state2,
        StdinState::Reading,
        "should be waiting for second line"
    );

    if let Some(ref mut stdin) = child.stdin {
        stdin.write_all(b"line2\n").ok();
        stdin.flush().ok();
    }

    let status = child.wait().expect("failed to wait");
    assert!(status.success());
}
