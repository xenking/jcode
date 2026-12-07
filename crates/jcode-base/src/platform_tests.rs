use super::*;

#[cfg(target_os = "linux")]
#[test]
fn is_process_running_excludes_unreaped_zombies() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    assert!(is_process_running(std::process::id()));
    let mut child = jcode_env::command("sh")
        .args(["-c", "exit 0"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn short-lived child");
    let pid = child.id();
    // Do not call try_wait: that would reap the zombie and miss the regression.
    let deadline = Instant::now() + Duration::from_secs(2);
    while is_process_running(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let reported_running = is_process_running(pid);
    let pid_still_exists = jcode_sys::kill(pid as i32, 0).is_ok();
    let status = child.wait().expect("reap test child");
    assert!(status.success());
    assert!(
        pid_still_exists,
        "the assertion must exercise an unreaped PID"
    );
    assert!(!reported_running, "an exited zombie cannot serve requests");
}

#[test]
fn desired_nofile_soft_limit_only_raises_when_possible() {
    assert_eq!(desired_nofile_soft_limit(1024, 524_288, 8192), Some(8192));
    assert_eq!(desired_nofile_soft_limit(8192, 524_288, 8192), None);
    assert_eq!(desired_nofile_soft_limit(1024, 4096, 8192), Some(4096));
}

#[cfg(unix)]
#[test]
fn spawn_detached_creates_new_session() {
    let parent_sid = jcode_sys::getsid_self();

    // Stay alive long enough for the parent to query the session id. Asking
    // `ps` inside the child was not portable: macOS has no `sid` keyword, and
    // its `sess` is a kernel pointer (0) rather than the session id.
    let mut cmd = jcode_env::command("sleep");
    cmd.arg("0.5")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    let mut child = super::spawn_detached(&mut cmd).expect("spawn detached child");
    let child_pid = child.id() as libc::pid_t;
    // pre_exec runs in the child after fork; give it a moment to call setsid.
    // SAFETY: getsid takes a pid and touches no memory.
    let mut child_sid = unsafe { libc::getsid(child_pid) };
    for _ in 0..100 {
        if child_sid == child_pid {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
        // SAFETY: getsid takes a pid and touches no memory.
        child_sid = unsafe { libc::getsid(child_pid) };
    }
    assert!(child_sid > 0, "getsid failed for the detached child");
    assert_eq!(
        child_sid, child_pid,
        "detached child should lead its own session"
    );
    assert_ne!(
        child_sid, parent_sid,
        "detached child should not share parent session"
    );

    let status = child.wait().expect("wait for child");
    assert!(status.success(), "child should exit successfully");
}

#[cfg(windows)]
#[test]
fn is_process_running_reports_exited_children_as_stopped() {
    use std::process::{Command, Stdio};
    use std::time::Duration;

    let mut cmd = jcode_env::command("cmd.exe");
    cmd.args(["/C", "ping -n 3 127.0.0.1 >NUL"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = cmd.spawn().expect("spawn child");
    let pid = child.id();
    assert!(
        super::is_process_running(pid),
        "child should initially be running"
    );

    let status = child.wait().expect("wait for child");
    assert!(status.success(), "child should exit successfully");
    std::thread::sleep(Duration::from_millis(100));

    assert!(
        !super::is_process_running(pid),
        "exited child should not be reported as running"
    );
}

#[cfg(windows)]
#[test]
fn signal_detached_process_group_terminates_descendant_tree() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let temp = tempfile::tempdir().expect("temp dir");
    let ready_path = temp.path().join("child-ready.txt");
    let survived_path = temp.path().join("child-survived.txt");
    let child_script_path = temp.path().join("child.cmd");
    let parent_script_path = temp.path().join("parent.cmd");
    let child_script = concat!(
        "@echo off\r\n",
        "echo ready>\"%~dp0child-ready.txt\"\r\n",
        "ping -n 6 127.0.0.1 >NUL\r\n",
        "echo survived>\"%~dp0child-survived.txt\"\r\n"
    );
    let parent_script = concat!(
        "@echo off\r\n",
        "start \"\" /B cmd.exe /D /C \"\"%~dp0child.cmd\"\"\r\n",
        "ping -n 30 127.0.0.1 >NUL\r\n"
    );
    std::fs::write(&child_script_path, child_script).expect("write child command script");
    std::fs::write(&parent_script_path, parent_script).expect("write parent command script");
    let mut cmd = jcode_env::command("cmd.exe");
    cmd.args(["/D", "/C"])
        .arg(&parent_script_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut parent = super::spawn_detached(&mut cmd).expect("spawn detached process tree");
    let parent_pid = parent.id();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready_path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(ready_path.exists(), "descendant should report ready");
    assert!(super::is_process_running(parent_pid));

    super::signal_detached_process_group(parent_pid, 0).expect("terminate process tree");
    let deadline = Instant::now() + Duration::from_secs(10);
    while super::is_process_running(parent_pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = parent.wait();

    assert!(!super::is_process_running(parent_pid), "parent should stop");
    std::thread::sleep(Duration::from_secs(6));
    assert!(
        !survived_path.exists(),
        "descendant should not survive termination of the detached process tree"
    );
}

#[cfg(windows)]
#[test]
fn spawn_replacement_process_returns_without_waiting_for_child_exit() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut cmd = jcode_env::command("cmd.exe");
    cmd.args(["/C", "ping -n 4 127.0.0.1 >NUL"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let start = Instant::now();
    let mut child = super::spawn_replacement_process(&mut cmd)
        .expect("spawn replacement process should succeed");
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "replacement spawn should not block, took {:?}",
        elapsed
    );
    assert!(
        child.try_wait().expect("poll child status").is_none(),
        "replacement child should still be running immediately after spawn"
    );

    child.kill().ok();
    let _ = child.wait();
}

#[cfg(unix)]
#[test]
fn a_failed_exec_leaves_sigpipe_ignored_so_a_closed_pipe_is_an_error_not_a_signal() {
    let disposition = || {
        // SAFETY: an all-zero sigaction is a valid value for this C struct.
        let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: a null new action makes this a read-only query into `current`.
        unsafe { libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut current) };
        current.sa_sigaction
    };
    // The Rust runtime ignores SIGPIPE; every test binary starts that way.
    assert_eq!(disposition(), libc::SIG_IGN);

    let mut missing = std::process::Command::new("/nonexistent/jcode-exec-target");
    let error = exec_keeping_sigpipe_ignored(&mut missing);

    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    assert_eq!(
        disposition(),
        libc::SIG_IGN,
        "std resets SIGPIPE to default before execve; a failed exec must undo that"
    );
}

#[test]
fn replace_process_env_overlay_reaches_child_but_explicit_wins() {
    jcode_env::set_var("JCODE_TEST_OVERLAY_EXEC", "1");
    jcode_env::set_var("JCODE_TEST_OVERLAY_EXPLICIT", "overlay");
    let mut cmd = std::process::Command::new("true");
    cmd.env("JCODE_TEST_OVERLAY_EXPLICIT", "explicit");
    super::apply_env_overlay_preserving_explicit(&mut cmd);
    let envs: std::collections::HashMap<_, _> = cmd
        .get_envs()
        .map(|(k, v)| (k.to_os_string(), v.map(|v| v.to_os_string())))
        .collect();
    assert_eq!(
        envs.get(std::ffi::OsStr::new("JCODE_TEST_OVERLAY_EXEC")),
        Some(&Some("1".into()))
    );
    assert_eq!(
        envs.get(std::ffi::OsStr::new("JCODE_TEST_OVERLAY_EXPLICIT")),
        Some(&Some("explicit".into()))
    );
}
