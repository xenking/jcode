use super::*;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;

/// The executable a process runs, from the kernel rather than its argv.
fn executable_of(pid: u32) -> Option<PathBuf> {
    jcode_sys::proc_pidpath(pid as i32).ok()
}

fn checkout_fixture() -> (tempfile::TempDir, MacHost, String) {
    // proc_pidpath reports the canonical path; macOS TMPDIR is under /var.
    let dir = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let root = dir.path();
    let repo = root.join("repo");
    std::fs::create_dir(&repo).unwrap();
    run(Command::new("git").arg("init").arg("-q").arg(&repo)).unwrap();
    std::fs::write(repo.join("Cargo.lock"), "original\n").unwrap();
    std::fs::write(repo.join("other"), "original\n").unwrap();
    std::fs::create_dir(repo.join("scripts")).unwrap();
    let script = repo.join("scripts/package-macos.sh");
    std::fs::write(&script, "#!/bin/sh\necho generated > Cargo.lock\nexit 1\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).unwrap();
    run(git(&repo).args(["add", "."])).unwrap();
    run(git(&repo).args([
        "-c",
        "commit.gpgsign=false",
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.com",
        "commit",
        "-qm",
        "initial",
    ]))
    .unwrap();
    let sha = output(git(&repo).args(["rev-parse", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();
    let worktree = root.join("worktree");
    run(git(&repo)
        .args(["worktree", "add", "--detach", "--quiet"])
        .arg(&worktree)
        .arg(&sha))
    .unwrap();
    let host = MacHost {
        developer_dir: "/Applications/Xcode.app/Contents/Developer".into(),
        layout: Layout {
            shaders: Shaders::Precompiled,
            jcode_repo: repo.clone(),
            desktop_repo: repo,
            jcode_worktree: worktree.clone(),
            desktop_worktree: worktree,
            cli_target_dir: root.join("cli-target"),
            desktop_target_dir: root.join("desktop-target"),
            dist_dir: root.join("dist"),
            app: root.join("app"),
            builds: root.join("builds"),
            acceptance_dir: root.join("rollout-acceptance"),
        },
        jcode_home: root.to_owned(),
        own_session: None,
        daemon_socket: root.join("daemon"),
        terminal_at_start: None,
        preparation: None,
    };
    (dir, host, sha)
}

#[test]
fn legacy_capability_probe_is_readonly_before_preparation() {
    let (_dir, host, _) = checkout_fixture();
    let listener = UnixListener::bind(host.control_socket().unwrap()).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["command"], "server:rollout_status");
        writeln!(
            stream,
            "{}",
            serde_json::json!({
                "type": "debug_response", "id": 1, "ok": false,
                "output": "Debug control is disabled"
            })
        )
        .unwrap();
    });
    let error = format!("{:#}", host.ensure_rollout_daemon().unwrap_err());
    assert!(error.contains("bootstrap-legacy-rollout.py"), "{error}");
    assert!(error.contains("--apply"), "{error}");
    assert!(error.contains("separate terminal"), "{error}");
    assert!(!host.layout.builds.exists());
    server.join().unwrap();
}

#[test]
fn legacy_daemon_requires_explicit_bootstrap_without_mutation() {
    let (_dir, host, _) = checkout_fixture();
    let listener = UnixListener::bind(host.control_socket().unwrap()).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["command"], "server:turn_activity");
        writeln!(
            stream,
            "{}",
            serde_json::json!({
                "type": "debug_response", "id": 1, "ok": false,
                "output": "Unknown server command: turn_activity"
            })
        )
        .unwrap();
    });
    let error = format!("{:#}", host.busy_sessions().unwrap_err());
    assert!(error.contains("legacy-bootstrap"), "{error}");
    assert!(
        !host.layout.builds.exists(),
        "legacy rejection staged files"
    );
    assert!(
        !host.layout.app.exists(),
        "legacy rejection changed the app"
    );
    server.join().unwrap();
}

#[test]
fn rollout_plan_reads_canonical_drain_without_dropping_initiator() {
    let (_dir, mut host, _) = checkout_fixture();
    host.own_session = Some("initiator".into());
    let listener = UnixListener::bind(host.control_socket().unwrap()).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["command"], "server:turn_activity");
        let snapshot = serde_json::json!({
            "busy_sessions": ["ask-blocked", "initiator", "in-tool"],
            "drain_sessions": ["initiator", "in-tool"],
        });
        writeln!(
            stream,
            "{}",
            serde_json::json!({
                "type": "debug_response", "id": 1, "ok": true,
                "output": snapshot.to_string(),
            })
        )
        .unwrap();
    });
    let blocking = host.busy_sessions().unwrap();
    server.join().unwrap();
    assert_eq!(blocking, vec!["initiator", "in-tool"]);
}

#[test]
fn failed_bundle_copy_never_removes_installed_app() {
    let (_dir, host, _) = checkout_fixture();
    std::fs::create_dir_all(&host.layout.app).unwrap();
    std::fs::write(host.layout.app.join("old-bundle"), "keep me").unwrap();
    let missing_package = host.jcode_home.join("missing-package.app");
    assert!(
        crate::server::rollout_fs::replace_bundle(
            &missing_package,
            &host.layout.app,
            &host.layout.app.with_file_name("Jcode.backup.app")
        )
        .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(host.layout.app.join("old-bundle")).unwrap(),
        "keep me",
        "failed replacement must not leave Applications without Jcode"
    );
}

#[test]
fn checkout_restores_generated_lockfile_but_refuses_other_changes() {
    let (_dir, host, sha) = checkout_fixture();
    let worktree = host.worktree(Repo::Desktop);
    std::fs::write(worktree.join("Cargo.lock"), "generated\n").unwrap();
    host.checkout(Repo::Desktop, &sha).unwrap();
    assert_eq!(
        std::fs::read_to_string(worktree.join("Cargo.lock")).unwrap(),
        "original\n"
    );
    std::fs::write(worktree.join("Cargo.lock"), "generated\n").unwrap();
    std::fs::write(worktree.join("other"), "user change\n").unwrap();
    assert!(host.checkout(Repo::Desktop, &sha).is_err());
    assert_eq!(
        std::fs::read_to_string(worktree.join("Cargo.lock")).unwrap(),
        "generated\n"
    );
    assert_eq!(
        std::fs::read_to_string(worktree.join("other")).unwrap(),
        "user change\n"
    );
}

#[test]
fn failed_packaging_restores_lockfile() {
    let (_dir, mut host, sha) = checkout_fixture();
    let pair = Pair {
        cli: sha.clone(),
        desktop: sha,
    };
    assert!(host.package_desktop(&pair).is_err());
    assert_eq!(
        std::fs::read_to_string(host.worktree(Repo::Desktop).join("Cargo.lock")).unwrap(),
        "original\n"
    );
    assert!(
        output(git(host.worktree(Repo::Desktop)).args(["status", "--porcelain"]))
            .unwrap()
            .is_empty()
    );
}

fn env_of(command: &Command, key: &str) -> Option<std::ffi::OsString> {
    command
        .get_envs()
        .find(|(name, _)| *name == key)
        .and_then(|(_, value)| value.map(ToOwned::to_owned))
}

fn pair_at(sha: &str) -> Pair {
    Pair {
        cli: sha.to_string(),
        desktop: sha.to_string(),
    }
}

#[test]
fn desktop_package_pins_build_metadata_to_the_pair_commit() {
    let (_dir, host, sha) = checkout_fixture();
    let command = host.desktop_package_command(&pair_at(&sha)).unwrap();
    assert_eq!(
        env_of(&command, "JCODE_BUILD_GIT_HASH").as_deref(),
        Some(std::ffi::OsStr::new(sha.as_str()))
    );
}

#[test]
fn precompiled_shaders_package_without_extra_features_even_with_a_stray_variable() {
    let (_dir, host, sha) = checkout_fixture();
    let command = host.desktop_package_command(&pair_at(&sha)).unwrap();
    assert_eq!(
        env_of(&command, "DEVELOPER_DIR").as_deref(),
        Some(host.developer_dir.as_os_str())
    );
    let entry = command
        .get_envs()
        .find(|(name, _)| *name == DESKTOP_FEATURES_ENV);
    assert_eq!(entry, Some((DESKTOP_FEATURES_ENV.as_ref(), None)));
}

#[test]
fn a_mac_without_metal_packages_desktop_with_runtime_shaders() {
    let (_dir, mut host, sha) = checkout_fixture();
    host.layout.shaders = Shaders::Runtime;
    host.developer_dir = "/Library/Developer/CommandLineTools".into();
    let script = host
        .worktree(Repo::Desktop)
        .join("scripts/package-macos.sh");
    std::fs::write(&script, "#!/bin/sh\n: ${DESKTOP_CARGO_FEATURES:-}\n").unwrap();
    let command = host.desktop_package_command(&pair_at(&sha)).unwrap();
    assert_eq!(
        env_of(&command, DESKTOP_FEATURES_ENV).as_deref(),
        Some(std::ffi::OsStr::new("gpui_platform/runtime_shaders"))
    );
    assert_eq!(
        env_of(&command, "DEVELOPER_DIR").as_deref(),
        Some(Path::new("/Library/Developer/CommandLineTools").as_os_str())
    );
}

#[test]
fn runtime_shaders_refuse_a_package_script_that_would_ignore_them() {
    let (_dir, mut host, sha) = checkout_fixture();
    host.layout.shaders = Shaders::Runtime;
    let error = host
        .desktop_package_command(&pair_at(&sha))
        .unwrap_err()
        .to_string();
    assert!(error.contains("no Metal toolchain"), "{error}");
}

#[test]
fn checkout_refuses_untracked_and_staged_files() {
    let (_dir, host, sha) = checkout_fixture();
    let worktree = host.worktree(Repo::Desktop);
    std::fs::write(worktree.join("new-file"), "keep\n").unwrap();
    assert!(host.checkout(Repo::Desktop, &sha).is_err());
    std::fs::remove_file(worktree.join("new-file")).unwrap();
    std::fs::write(worktree.join("Cargo.lock"), "staged\n").unwrap();
    run(git(worktree).args(["add", "Cargo.lock"])).unwrap();
    assert!(host.checkout(Repo::Desktop, &sha).is_err());
    assert_eq!(
        std::fs::read_to_string(worktree.join("Cargo.lock")).unwrap(),
        "staged\n"
    );
}

#[test]
fn cli_build_pins_metadata_to_checkout() {
    let (_dir, host, sha) = checkout_fixture();
    let pair = Pair {
        cli: sha.clone(),
        desktop: sha.clone(),
    };
    let command = host.cli_build_command(&pair);
    assert_eq!(
        command
            .get_envs()
            .find(|(key, _)| *key == "JCODE_BUILD_GIT_HASH")
            .and_then(|(_, value)| value),
        Some(sha.as_ref())
    );
}

#[test]
fn build_output_never_reaches_the_json_receipt() {
    const CHILD: &str = "JCODE_ROLLOUT_STDOUT_TEST_CHILD";
    if jcode_env::var_os(CHILD).is_some() {
        let (_dir, host, _) = checkout_fixture();
        host.run_admitted(Command::new("echo").arg("packaging noise"))
            .unwrap();
        return;
    }
    let result = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cli::rollout_host::tests::build_output_never_reaches_the_json_receipt",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(result.status.success());
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    assert!(!text(&result.stdout).contains("packaging noise"));
    assert!(text(&result.stderr).contains("packaging noise"));
}

#[test]
fn runtime_dir_ignores_agent_tmpdir() {
    const CHILD: &str = "JCODE_ROLLOUT_RUNTIME_TEST_CHILD";
    if jcode_env::var_os(CHILD).is_some() {
        let expected = output(Command::new("getconf").arg("DARWIN_USER_TEMP_DIR")).unwrap();
        let actual = rollout_runtime_dir().unwrap();
        assert_eq!(actual, PathBuf::from(expected.trim()));
        assert_ne!(actual, std::env::temp_dir());
        return;
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cli::rollout_host::tests::runtime_dir_ignores_agent_tmpdir",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("TMPDIR", "/tmp/jcode-rollout-foreign-tmp")
        .env_remove("JCODE_RUNTIME_DIR")
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn legacy_daemon_without_identity_stays_unknown_across_hardlink_aliases() {
    const CHILD: &str = "JCODE_ROLLOUT_HARDLINK_TEST_SOCKET";
    if let Some(socket) = jcode_env::var_os(CHILD) {
        let listener = UnixListener::bind(socket).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut request)
            .unwrap();
        writeln!(stream, "{{\"type\":\"pong\",\"id\":1}}").unwrap();
        loop {
            std::thread::park();
        }
    }
    let (_dir, host, _) = checkout_fixture();
    let version = host.layout.builds.join("versions/483d7848f/jcode");
    let alias = host.jcode_home.join("target/release/jcode");
    std::fs::create_dir_all(version.parent().unwrap()).unwrap();
    std::fs::create_dir_all(alias.parent().unwrap()).unwrap();
    std::fs::hard_link(std::env::current_exe().unwrap(), &version).unwrap();
    std::fs::hard_link(&version, &alias).unwrap();
    let mut child = Command::new(&alias)
        .args(["--exact", "cli::rollout_host::tests::legacy_daemon_without_identity_stays_unknown_across_hardlink_aliases", "--nocapture"])
        .env(CHILD, &host.daemon_socket)
        .stdout(Stdio::null())
        .spawn().unwrap();
    let pid = child.id();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !host.daemon_socket.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let observed_exe = executable_of(pid);
    let replacement = alias.with_extension("replacement");
    std::fs::write(&replacement, "a different build inode\n").unwrap();
    std::fs::rename(replacement, &alias).unwrap();
    let deployed = host.deployed();
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(
        observed_exe.as_deref(),
        Some(alias.as_path()),
        "fixture must reproduce the non-versioned proc_pidpath alias"
    );
    assert_eq!(deployed.daemon_pid, None);
    assert_eq!(
        deployed.daemon_label, None,
        "legacy identity must stay unknown, kernel alias was {observed_exe:?}"
    );
}

#[test]
fn daemon_identity_comes_from_socket_with_same_process_client_open() {
    use std::os::unix::net::UnixStream;
    let (_dir, host, _) = checkout_fixture();
    let listener = UnixListener::bind(&host.daemon_socket).unwrap();
    let _client = UnixStream::connect(&host.daemon_socket).unwrap();
    let (_accepted_client, _) = listener.accept().unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            return false;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["type"], "ping");
            writeln!(
                stream,
                "{}",
                serde_json::json!({
                    "type": "pong", "id": request["id"],
                    "daemon_identity": {
                        "pid": std::process::id(),
                        "binary_path": std::env::current_exe().unwrap(),
                        "git_hash": "483d7848f1234567890",
                        "generation": 1
                    }
                })
            )
            .unwrap();
        }
        true
    });
    let deployed = host.deployed();
    let identity = host.daemon();
    let answered = server.join().unwrap();
    assert!(
        answered,
        "MacHost must query the socket, not pick a path from lsof"
    );
    assert_eq!(deployed.daemon_pid, Some(std::process::id()));
    assert_eq!(deployed.daemon_label.as_deref(), Some("483d7848f"));
    assert_eq!(
        identity,
        Some((std::process::id(), Some("483d7848f".into())))
    );
}

#[test]
fn daemon_identity_rejects_mismatched_peer_and_malformed_identity() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let pid = std::process::id();
    let server = std::thread::spawn(move || {
        for (reported_pid, binary_path, git_hash) in [
            (pid + 1, "/target/jcode", "483d7848f"),
            (pid, "relative/jcode", "483d7848f"),
            (pid, "/target/jcode", "not-a-hash"),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut request)
                .unwrap();
            writeln!(stream, "{}", serde_json::json!({
                "type": "pong", "id": 1,
                "daemon_identity": {"pid": reported_pid, "binary_path": binary_path, "git_hash": git_hash, "generation": 1}
            })).unwrap();
        }
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut request)
            .unwrap();
        writeln!(stream, "{{\"type\":\"pong\",\"id\":1}}").unwrap();
    });
    for _ in 0..4 {
        assert!(
            daemon_identity(&socket).is_none(),
            "must not trust a false identity or use self as legacy fallback"
        );
    }
    server.join().unwrap();
}

#[test]
fn live_workers_come_from_daemon_not_stale_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = std::thread::spawn(move || {
        for (expected, members) in [
            (
                "comm_list_sessions",
                serde_json::json!([
                    {"session_id":"root", "is_headless":false, "status":"running"}
                ]),
            ),
            (
                "comm_list",
                serde_json::json!([
                    {"session_id":"stale", "is_headless":true, "status":"stopped"},
                    {"session_id":"live", "is_headless":true, "status":"running"},
                    {"session_id":"self", "is_headless":true, "status":"running"}
                ]),
            ),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["type"], expected);
            writeln!(stream, "{{\"type\":\"ack\",\"id\":1}}").unwrap();
            writeln!(
                stream,
                "{}",
                serde_json::json!({"type":"comm_members","id":1,"members":members})
            )
            .unwrap();
        }
    });
    let workers = live_workers(&socket, Some("self")).unwrap();
    server.join().unwrap();
    assert_eq!(
        workers,
        [
            ("live".into(), "running".into()),
            ("stale".into(), "stopped".into())
        ]
    );
}

#[test]
fn live_workers_fail_closed_when_daemon_is_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    assert!(live_workers(&dir.path().join("missing.sock"), None).is_err());
}
