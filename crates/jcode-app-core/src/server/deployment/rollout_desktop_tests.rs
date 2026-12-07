use super::*;

#[test]
fn restart_windows_accept_unchanged_snapshots_but_not_previous_pid_owners() {
    let root = tempfile::tempdir().unwrap();
    let windows = root.path().join("windows");
    std::fs::create_dir(&windows).unwrap();
    let generation = std::time::SystemTime::now() - Duration::from_secs(30);
    let fixture = |pid, window| {
        serde_json::json!({
            "pid": pid, "window": window, "updated_at_ms": 1,
            "args": [], "env": [],
            "snapshot": {"format_version": 1, "active": 0, "slots": []}
        })
    };
    let save = |name: &str, value: serde_json::Value| {
        let path = windows.join(name);
        std::fs::write(&path, value.to_string()).unwrap();
        path
    };
    let stale = save("42-1.json", fixture(42, 1));
    std::fs::File::options()
        .write(true)
        .open(stale)
        .unwrap()
        .set_modified(generation - Duration::from_secs(1))
        .unwrap();
    save("42-7.json", fixture(42, 7));
    save("42-3.json", fixture(42, 3));
    save("43-2.json", fixture(43, 2));
    let saved = read_restart_windows(root.path(), 42, generation).unwrap();
    assert_eq!(
        saved
            .into_iter()
            .map(|window| window.window)
            .collect::<Vec<_>>(),
        [3, 7]
    );
    assert!(read_restart_windows(root.path(), 44, generation).is_err());
    save("42-8.json", fixture(44, 8));
    assert!(read_restart_windows(root.path(), 42, generation).is_err());
}

#[test]
fn restart_windows_accept_the_spaces_snapshot_format_and_refuse_unknown_ones() {
    let root = tempfile::tempdir().unwrap();
    let windows = root.path().join("windows");
    std::fs::create_dir(&windows).unwrap();
    let generation = std::time::SystemTime::now() - Duration::from_secs(30);
    let save = |window: u64, version: u64| {
        let value = serde_json::json!({
            "pid": 42, "window": window, "updated_at_ms": 1,
            "args": [], "env": [],
            "snapshot": {"format_version": version, "active": 0, "slots": []}
        });
        std::fs::write(windows.join(format!("42-{window}.json")), value.to_string()).unwrap();
    };
    save(1, 2);
    assert_eq!(
        read_restart_windows(root.path(), 42, generation)
            .unwrap()
            .len(),
        1
    );
    save(2, 3);
    assert!(read_restart_windows(root.path(), 42, generation).is_err());
}

#[test]
fn a_scratch_tmpdir_does_not_hide_a_user_runtime_process() {
    // A rollout-launched Desktop inherits the daemon's TMPDIR (a scratch
    // dir) yet serves the user's runtime, like every jcode process does.
    let runtime = user_runtime_dir().unwrap();
    let home = Path::new("/Users/u");
    let env = |_| {
        Some(vec![
            "HOME=/Users/u".to_string(),
            "TMPDIR=/Users/u/.jcode/scratch".to_string(),
        ])
    };
    assert!(process_has_user_environment_with(77, home, &runtime, env, |_| true).unwrap());
    let pinned = |_| {
        Some(vec![
            "HOME=/Users/u".to_string(),
            "JCODE_RUNTIME_DIR=/elsewhere".to_string(),
        ])
    };
    assert!(!process_has_user_environment_with(77, home, &runtime, pinned, |_| true).unwrap());
}

#[test]
fn a_process_that_exited_mid_census_owns_nothing() {
    let home = Path::new("/Users/u");
    let runtime = Path::new("/run/u");
    // Listed by ps, gone before its environment could be read.
    assert!(!process_has_user_environment_with(77, home, runtime, |_| None, |_| false).unwrap());
    // Alive but unreadable still fails closed.
    assert!(process_has_user_environment_with(77, home, runtime, |_| None, |_| true).is_err());
    let env = |_| {
        Some(vec![
            "HOME=/Users/u".to_string(),
            "JCODE_RUNTIME_DIR=/run/u".to_string(),
        ])
    };
    assert!(process_has_user_environment_with(77, home, runtime, env, |_| true).unwrap());
}

#[test]
fn desktop_launch_never_inherits_the_daemon_runtime_pin() {
    use jcode_build_support::runtime_generation::{GENERATION_ENV, RELOAD_ID_ENV, TARGET_ENV};
    for app in [
        Path::new("/Applications/Jcode.app"),
        Path::new("/tmp/Other/Jcode.app"),
    ] {
        let command = launch_command(app);
        let removed: Vec<_> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        for key in [TARGET_ENV, RELOAD_ID_ENV, GENERATION_ENV] {
            assert!(
                removed.iter().any(|k| k == key),
                "{} launch keeps {key}",
                app.display()
            );
        }
    }
}

#[test]
fn malformed_bridge_process_census_fails_closed() {
    for listing in [
        "bad 77 1 jcode api-bridge",
        "501 bad 1 api-bridge",
        "501 77 bad api-bridge",
    ] {
        assert!(bridges_from_listing(listing, 501, 1, |_, _| Ok(None)).is_err());
    }
}
const IDLE: &str = "p77\nf3\nd0x1\nn/fixture/run/jcode-api.sock\n";
const CLIENT: &str = "p77\nf3\nd0x1\nn/fixture/run/jcode-api.sock\nf4\nd0x2\nn->0x3\n";
const INCOMPLETE: &str = "p77\nf3\nd0x1\nn/fixture/run/jcode-api.sock\nf4\nd0x2\n";
struct FakeBridge {
    snapshots: std::collections::VecDeque<Option<&'static str>>,
    signals: Vec<(i32, Duration)>,
    elapsed: Duration,
    alive: bool,
    exit_on_term: bool,
    exit_at: Option<Duration>,
    request: Option<jcode_sdk::Error>,
    exits_during_inspection: bool,
}

impl BridgeRetirement for FakeBridge {
    fn request(&mut self) -> jcode_sdk::Result<()> {
        match &self.request {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }
    fn alive(&mut self) -> Result<bool> {
        Ok(self.alive)
    }
    fn no_clients(&mut self) -> Result<bool> {
        if self.exits_during_inspection {
            self.alive = false;
            return Err(std::io::Error::from_raw_os_error(libc::ENOENT).into());
        }
        // The last snapshot persists: a re-read observes the same state.
        let listing = if self.snapshots.len() > 1 {
            self.snapshots.pop_front()
        } else {
            self.snapshots.front().copied()
        }
        .expect("missing lsof snapshot")
        .context("lsof failed")?;
        Ok(only_listener(
            &parse_unix_sockets(listing),
            Path::new("/fixture/run/jcode-api.sock"),
        ))
    }
    fn signal(&mut self, signal: i32) -> Result<()> {
        self.signals.push((signal, self.elapsed));
        if signal == libc::SIGKILL || self.exit_on_term {
            self.alive = false;
        }
        Ok(())
    }
    fn wait(&mut self, duration: Duration) {
        self.elapsed += duration;
        if self.exit_at.is_some_and(|exit_at| self.elapsed >= exit_at) {
            self.alive = false;
        }
    }
}

fn fake_bridge(
    snapshots: &[Option<&'static str>],
    exit_on_term: bool,
) -> (BridgeProcess, FakeBridge) {
    (
        BridgeProcess {
            pid: 77,
            parent_pid: 1,
            executable: "/fixture/old/jcode".into(),
            start: std::time::UNIX_EPOCH,
            sockets: vec!["/fixture/run/jcode-api.sock".into()],
            devices: vec![],
        },
        FakeBridge {
            snapshots: snapshots.iter().copied().collect(),
            signals: vec![],
            elapsed: Duration::ZERO,
            alive: true,
            exit_on_term,
            exit_at: None,
            request: Some(jcode_sdk::Error::new(
                jcode_sdk::ErrorKind::UnsupportedCapability,
                "fixture",
            )),
            exits_during_inspection: false,
        },
    )
}

#[test]
fn bridge_identity_race_waits_for_exit_but_rejects_live_or_changed_pids() {
    let (process, _) = fake_bridge(&[], false);
    for scenario in 0..5 {
        let checks = std::cell::Cell::new(0);
        let waits = std::cell::Cell::new(0);
        let result = process.is_live_with(
            || {
                checks.set(checks.get() + 1);
                if scenario == 4 {
                    bail!("permission denied");
                }
                Ok(scenario != 0 || checks.get() < 3)
            },
            || match scenario {
                2 => (Ok(process.start + Duration::from_secs(1)), None),
                3 => (
                    Err(anyhow::anyhow!("missing start")),
                    Some("/foreign".into()),
                ),
                _ => (Err(anyhow::anyhow!("missing start")), None),
            },
            |_| waits.set(waits.get() + 1),
        );
        if scenario == 0 {
            assert!(!result.unwrap());
            assert_eq!(waits.get(), 2);
        } else {
            assert!(result.is_err());
            assert_eq!(waits.get(), if scenario == 1 { 5 } else { 0 });
        }
    }
}

#[test]
fn census_rechecks_an_inconclusive_socket_snapshot_before_skipping_an_exit() {
    let live = std::cell::Cell::new(true);
    let waits = std::cell::Cell::new(0);
    let snapshot = inspect_bridge_sockets_with(
        || bail!("lsof exited with exit status: 1"),
        || Ok(live.get()),
        |duration| {
            assert_eq!(duration, Duration::from_millis(200));
            waits.set(waits.get() + 1);
            live.set(false);
        },
    )
    .unwrap();
    assert!(snapshot.is_none());
    assert_eq!(waits.get(), 1);
}

#[test]
fn census_never_skips_a_live_unreadable_or_changed_bridge() {
    for changed in [false, true] {
        let waits = std::cell::Cell::new(0);
        let snapshots = std::cell::Cell::new(0);
        let result = inspect_bridge_sockets_with(
            || {
                snapshots.set(snapshots.get() + 1);
                bail!("lsof exited with exit status: 1")
            },
            || {
                if changed {
                    bail!("identity changed since discovery");
                }
                Ok(true)
            },
            |_| waits.set(waits.get() + 1),
        );
        let Err(error) = result else {
            panic!("ambiguous inspection must block rollout");
        };
        if changed {
            assert!(error.to_string().contains("identity changed"));
            assert_eq!(snapshots.get(), 1);
            assert_eq!(waits.get(), 0);
        } else {
            assert!(error.to_string().contains("lsof"));
            assert_eq!(snapshots.get(), INSPECTION_ATTEMPTS);
            assert_eq!(waits.get(), INSPECTION_ATTEMPTS - 1);
        }
    }
}

#[test]
fn census_keeps_a_foreign_bridge_if_a_reinspection_succeeds() {
    let attempts = std::cell::Cell::new(0);
    let result = inspect_bridge_sockets_with(
        || {
            attempts.set(attempts.get() + 1);
            if attempts.get() == 1 {
                bail!("lsof exited with exit status: 1");
            }
            Ok(parse_unix_sockets(
                "f3\nd0x777\nn/fixture/run/jcode-api.sock",
            ))
        },
        || Ok(true),
        |_| {},
    )
    .unwrap()
    .expect("successful inspection must retain the foreign candidate");
    assert_eq!(attempts.get(), 2);
    assert_eq!(result.devices, ["0x777"]);
    assert_eq!(result.paths, [PathBuf::from("/fixture/run/jcode-api.sock")]);
}

#[test]
fn stale_ps_row_for_unreaped_bridge_is_skipped_before_identity_construction() {
    let mut child = Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let uid = jcode_sys::geteuid();
    let pid = child.id();
    let listing = format!("{uid} {pid} {} fixture api-bridge", std::process::id());
    drop(child.stdin.take());
    // Observe the exited child without wait()/try_wait(), which reaps it.
    let mut zombie = false;
    for _ in 0..100 {
        let status = output(Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]));
        if status.is_ok_and(|state| state.trim_start().starts_with('Z')) {
            zombie = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let unused = Path::new("/fixture/not-used-for-a-dead-pid");
    let result = listed_user_bridges(&listing, uid, unused, unused, unused);
    assert!(child.wait().unwrap().success());
    assert!(zombie, "fixture did not enter the unreaped zombie state");
    assert!(result.unwrap().is_empty());
}

#[test]
fn census_early_inspection_retries_ambiguity_but_not_generation_change() {
    use bridge_discovery::{Generation, discover_identity_with};

    let start = std::time::UNIX_EPOCH;
    let replacement = start + Duration::from_secs(1);
    for (observed, changed, expected_waits) in [
        (Generation::Zombie(start), false, 1),
        (Generation::Live(replacement), true, 0),
        (Generation::Zombie(replacement), true, 0),
    ] {
        let waits = std::cell::Cell::new(0);
        let mut observations = [
            Ok(Generation::Live(start)),
            if changed {
                Ok(observed)
            } else {
                Err(anyhow::anyhow!("transitional identity read failure"))
            },
            Ok(observed),
        ]
        .into_iter();
        let result = discover_identity_with(
            77,
            || observations.next().expect("unexpected identity read"),
            || bail!("cannot inspect environment or executable"),
            |_| waits.set(waits.get() + 1),
        );
        assert_eq!(waits.get(), expected_waits);
        if changed {
            let Err(error) = result else {
                panic!("a changed generation must block rollout");
            };
            assert!(error.to_string().contains("identity changed"));
        } else {
            assert!(result.unwrap().is_none());
        }
    }
}

#[test]
fn failed_identity_never_sends_retirement_or_signal() {
    struct Inconclusive<'a> {
        process: &'a BridgeProcess,
        fake: FakeBridge,
    }
    impl BridgeRetirement for Inconclusive<'_> {
        fn request(&mut self) -> jcode_sdk::Result<()> {
            panic!("identity not established")
        }
        fn alive(&mut self) -> Result<bool> {
            self.process.is_live_with(
                || Ok(true),
                || (Err(anyhow::anyhow!("missing start")), None),
                |_| {},
            )
        }
        fn no_clients(&mut self) -> Result<bool> {
            panic!("identity not established")
        }
        fn signal(&mut self, signal: i32) -> Result<()> {
            self.fake.signal(signal)
        }
        fn wait(&mut self, _: Duration) {}
    }
    let (process, fake) = fake_bridge(&[], false);
    let mut ops = Inconclusive {
        process: &process,
        fake,
    };
    assert!(retire_with_fallback(&process, &mut ops).is_err());
    assert!(ops.fake.signals.is_empty());
}

#[test]
fn legacy_clientless_exits_and_survivor_is_killed_after_five_seconds() {
    for exit_on_term in [true, false] {
        let (process, mut fake) = fake_bridge(&[Some(IDLE), Some(IDLE), Some(IDLE)], exit_on_term);
        retire_foreign_bridges(&[process], Path::new("/fixture/new/jcode"), |bridge| {
            retire_with_fallback(bridge, &mut fake)
        })
        .unwrap();
        assert_eq!(fake.signals[0], (libc::SIGTERM, Duration::from_secs(1)));
        if exit_on_term {
            assert_eq!(fake.signals.len(), 1);
        } else {
            assert_eq!(
                fake.signals,
                vec![
                    (libc::SIGTERM, Duration::from_secs(1)),
                    (libc::SIGKILL, Duration::from_secs(6))
                ]
            );
        }
        assert!(!fake.alive);
        let target = Path::new("/fixture/new/jcode");
        let bridge = BridgeProcess {
            pid: 88,
            parent_pid: 1,
            executable: target.into(),
            start: std::time::UNIX_EPOCH,
            sockets: vec!["/fixture/new.sock".into()],
            devices: vec!["0x88".into()],
        };
        let desktop = UnixSockets {
            peers: vec!["0x88".into()],
            ..Default::default()
        };
        assert!(
            verify_desktop_connections(
                &[desktop],
                &[bridge],
                target,
                Path::new("/fixture/new.sock")
            )
            .unwrap()
        );
    }
}

#[test]
fn legacy_clients_or_inconclusive_lsof_block_rollout_and_report_command() {
    for snapshots in [
        &[Some(CLIENT)][..],
        &[None][..],
        &[Some(INCOMPLETE)][..],
        &[Some(IDLE), Some(CLIENT)][..],
        &[Some(IDLE), None][..],
    ] {
        let (process, mut fake) = fake_bridge(snapshots, false);
        let error = retire_foreign_bridges(&[process], Path::new("/fixture/new/jcode"), |bridge| {
            retire_with_fallback(bridge, &mut fake)
        })
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("77")
                && error.contains("/fixture/old/jcode")
                && error.contains("lsof -nP -a -p 77 -U"),
            "{error}"
        );
        assert!(fake.signals.is_empty());
    }
}

#[test]
fn vanished_listener_only_allows_rollout_after_bridge_exits() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("jcode-api.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let (mut process, _) = fake_bridge(&[], false);
    process.executable = "/Applications/Jcode.app/Contents/MacOS/jcode".into();
    process.sockets = vec![socket.clone()];

    // Bridge discovery saw the listener. Shutdown withdraws the socket
    // before draining clients, so the PID can still be live at connect.
    drop(listener);
    std::fs::remove_file(&socket).unwrap();
    let error = jcode_sdk::bundle_bridge::retire_bridge_if_pid(
        &socket,
        process.pid,
        Duration::from_secs(1),
    )
    .unwrap_err();
    assert_eq!(error.kind, jcode_sdk::ErrorKind::Transport);

    for exit_at in [None, Some(Duration::from_millis(200))] {
        let mut fake = FakeBridge {
            request: Some(error.clone()),
            exit_at,
            ..fake_bridge(&[], false).1
        };
        let result = retire_foreign_bridges(
            std::slice::from_ref(&process),
            Path::new("/Applications/.Jcode.incoming.app/Contents/MacOS/jcode"),
            |bridge| retire_with_fallback(bridge, &mut fake),
        );
        if exit_at.is_some() {
            result.unwrap();
            assert!(!fake.alive);
        } else {
            let failure = format!("{:#}", result.unwrap_err());
            assert!(failure.contains("foreign bridge 77"), "{failure}");
            assert!(failure.contains(&error.to_string()), "{failure}");
            assert!(fake.alive);
        }
        assert!(fake.signals.is_empty());
    }
}

#[test]
fn bridge_exit_during_late_socket_inspection_is_not_a_rollout_failure() {
    let (process, mut bridge) = fake_bridge(&[], false);
    bridge.request = None;
    bridge.exits_during_inspection = true;
    retire_with_fallback(&process, &mut bridge).unwrap();
    assert!(!bridge.alive);
    assert!(bridge.signals.is_empty());
}

#[test]
fn retirement_api_waits_before_fallback_and_rechecks_before_kill() {
    let (process, mut fake) = fake_bridge(&[Some(IDLE), Some(IDLE), Some(CLIENT)], false);
    fake.request = None;
    assert!(retire_with_fallback(&process, &mut fake).is_err());
    assert_eq!(fake.signals, vec![(libc::SIGTERM, Duration::from_secs(6))]);
    assert_eq!(fake.elapsed, Duration::from_secs(11));
}
#[test]
fn orphaned_backup_bridge_is_not_overlooked_during_swap() {
    let app = PathBuf::from("/fixture/Applications/Jcode.app");
    let old_bridge = PathBuf::from("/fixture/backup/Jcode.app/Contents/MacOS/jcode");
    let listing = "501 77 1 /fixture/backup/Jcode.app/Contents/MacOS/jcode api-bridge\n502 78 1 /other/jcode api-bridge\n501 79 1 /other/jcode version\n";
    let processes = bridges_from_listing(listing, 501, 42, |pid, parent_pid| {
        assert_eq!((pid, parent_pid), (77, 1));
        Ok(Some(BridgeProcess {
            pid,
            parent_pid,
            executable: old_bridge.clone(),
            start: std::time::UNIX_EPOCH,
            sockets: vec![PathBuf::from("/fixture/run/jcode-api.sock")],
            devices: vec!["0x777".into()],
        }))
    })
    .unwrap();
    let mut retired = Vec::new();
    retire_foreign_bridges(&processes, &app.join("Contents/MacOS/jcode"), |bridge| {
        retired.push(bridge.pid);
        Ok(())
    })
    .unwrap();
    assert_eq!(retired, vec![77]);
}

#[test]
fn orphan_selection_sends_real_retirement_request() {
    use std::io::{BufRead, BufReader, Write};
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("bridge.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut frame = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut frame)
            .unwrap();
        let request: serde_json::Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(request["req"], "retire_bridge");
        stream
            .write_all(b"{\"v\":1,\"reply_to\":1,\"ev\":\"bridge_retiring\"}\n")
            .unwrap();
    });
    let process = BridgeProcess {
        pid: std::process::id(),
        parent_pid: 1,
        executable: "/fixture/backup/Jcode.app/Contents/MacOS/jcode".into(),
        start: std::time::UNIX_EPOCH,
        sockets: vec![socket],
        devices: vec![],
    };
    retire_foreign_bridges(&[process], Path::new("/fixture/new/jcode"), |bridge| {
        jcode_sdk::bundle_bridge::retire_bridge_if_pid(
            &bridge.sockets[0],
            bridge.pid,
            Duration::from_secs(2),
        )?;
        Ok(())
    })
    .unwrap();
    server.join().unwrap();
}

#[test]
fn stale_pid_generation_does_not_send_retirement_to_live_listener() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("bridge.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let pid = std::process::id();
    let process = BridgeProcess {
        pid,
        parent_pid: 1,
        executable: executable_of(pid).unwrap(),
        start: started_at(pid).unwrap() - Duration::from_micros(1),
        sockets: vec![socket.clone()],
        devices: vec![],
    };
    let error = retire_with_fallback(
        &process,
        &mut SystemBridgeRetirement {
            process: &process,
            socket: &socket,
        },
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("identity changed since discovery"));
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn listener_snapshot_refuses_clients_and_missing_fields() {
    let socket = Path::new("/fixture/run/jcode-api.sock");
    let listener = "p123\nf3\nd0x1\nn/fixture/run/jcode-api.sock\n";
    assert!(only_listener(&parse_unix_sockets(listener), socket));
    let client = format!("{listener}f4\nd0x2\nn/fixture/run/jcode-api.sock\n");
    assert!(!only_listener(&parse_unix_sockets(&client), socket));
    let incomplete = format!("{listener}f4\nd0x2\n");
    assert!(!only_listener(&parse_unix_sockets(&incomplete), socket));
}

#[test]
fn foreign_bridge_serving_desktop_must_fail_verification() {
    let app = PathBuf::from("/fixture/Applications/Jcode.app");
    let valid = BridgeProcess {
        pid: 12,
        parent_pid: 11,
        executable: app.join("Contents/MacOS/jcode"),
        start: std::time::UNIX_EPOCH,
        sockets: vec![PathBuf::from("/fixture/run/jcode-api-new.sock")],
        devices: vec!["0x123".into()],
    };
    let foreign = BridgeProcess {
        pid: 77,
        parent_pid: 1,
        executable: PathBuf::from("/fixture/backup/Jcode.app/Contents/MacOS/jcode"),
        start: std::time::UNIX_EPOCH,
        sockets: vec![PathBuf::from("/fixture/run/jcode-api.sock")],
        devices: vec!["0x777".into()],
    };
    let target = app.join("Contents/MacOS/jcode");
    let desktop = UnixSockets {
        peers: vec!["0x777".into()],
        ..Default::default()
    };
    assert!(
        verify_desktop_connections(
            &[desktop],
            &[valid, foreign],
            &target,
            Path::new("/fixture/run/jcode-api-new.sock")
        )
        .is_err()
    );
}
#[test]
fn desktop_quit_never_targets_daemon_or_unrelated_bundle_cli() {
    let app = PathBuf::from("/fixture/Applications/Jcode.app");
    let desktop = app.join("Contents/MacOS/jcode-desktop");
    let cli = app.join("Contents/MacOS/jcode");
    let processes = vec![
        (10, 1, desktop),
        (11, 10, cli.clone()),
        (12, 1, cli.clone()),
        (13, 1, cli),
    ];
    assert_eq!(desktop_owned_pids(&processes, &app, 12), vec![10]);
}

#[test]
fn isolated_desktop_bridge_discovery_uses_real_processes_and_socket() {
    for role in [BridgeFixture::Bundle, BridgeFixture::ForeignShared] {
        exercise_live_desktop_connection(role);
    }
}

fn bundle_bridge(pid: u32, executable: &Path, device: &str) -> BridgeProcess {
    BridgeProcess {
        pid,
        parent_pid: 1,
        executable: executable.into(),
        start: std::time::UNIX_EPOCH,
        sockets: vec!["/fixture/run/jcode-api.sock".into()],
        devices: vec!["0x1".into(), device.into()],
    }
}

fn desktop_client(pid: u32, executable: &str, peer: &str) -> DesktopClient {
    DesktopClient {
        pid,
        executable: executable.into(),
        sockets: UnixSockets {
            peers: vec![peer.into()],
            ..Default::default()
        },
    }
}

#[test]
fn development_desktop_sharing_a_rollout_bridge_is_refused_by_name() {
    let app = PathBuf::from("/fixture/Applications/Jcode.app");
    let bridges = [bundle_bridge(
        77,
        &app.join("Contents/MacOS/jcode"),
        "0x777",
    )];
    let installed = "/fixture/Applications/Jcode.app/Contents/MacOS/jcode-desktop";
    let development = "/work/jcode-desktop/target/debug/jcode-desktop";
    // The installed Desktop is quit by the rollout, and a Desktop on an
    // unrelated socket is not cut by bridge retirement.
    refuse_foreign_desktop_clients(
        &[
            desktop_client(10, installed, "0x777"),
            desktop_client(502, development, "0x999"),
        ],
        &bridges,
        &app,
    )
    .unwrap();
    let error = refuse_foreign_desktop_clients(
        &[
            desktop_client(10, installed, "0x777"),
            desktop_client(501, development, "0x777"),
        ],
        &bridges,
        &app,
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("Desktop 501")
            && error.contains(development)
            && error.contains("bridge 77")
            && !error.contains("Desktop 10 "),
        "{error}"
    );
}

#[test]
fn inconclusive_bridge_inspection_is_reread_before_blocking() {
    let (process, mut fake) = fake_bridge(&[None, Some(IDLE), Some(IDLE)], true);
    // The bridge acknowledged retirement but is still draining.
    fake.request = None;
    retire_with_fallback(&process, &mut fake).unwrap();
    assert!(!fake.alive);
    assert_eq!(fake.signals.len(), 1);
    assert_eq!(fake.signals[0].0, libc::SIGTERM);
}

#[test]
fn withdrawn_listener_is_judged_by_the_bridge_pid_not_the_socket_path() {
    use std::os::fd::OwnedFd;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("jcode-api.sock");
    let spawn = |stdin: Stdio| {
        Command::new("/bin/sleep")
            .arg("30")
            .stdin(stdin)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let identify = |pid: u32| BridgeProcess {
        pid,
        parent_pid: std::process::id(),
        executable: executable_of(pid).unwrap(),
        start: started_at(pid).unwrap(),
        sockets: vec![socket.clone()],
        devices: vec![],
    };
    let mut drained = spawn(Stdio::null());
    let (held, _client) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut serving = spawn(Stdio::from(OwnedFd::from(held)));
    let drained_bridge = identify(drained.id());
    let serving_bridge = identify(serving.id());
    let idle = |bridge: &BridgeProcess| {
        SystemBridgeRetirement {
            process: bridge,
            socket: &socket,
        }
        .no_clients()
    };
    // Retirement unlinked the listener while the PID drains.
    let vanished = (idle(&drained_bridge), idle(&serving_bridge));
    // A client then respawned a bridge on the same path.
    let successor = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let replaced = (idle(&drained_bridge), idle(&serving_bridge));
    drop(successor);
    for child in [&mut drained, &mut serving] {
        let _ = child.kill();
        let _ = child.wait();
    }
    for (drained, serving) in [vanished, replaced] {
        assert!(drained.unwrap(), "a drained bridge is idle");
        assert!(!serving.unwrap(), "a bridge with a client is not idle");
    }
}

#[test]
fn bridge_respawned_during_retirement_is_retired_on_the_next_census() {
    let target = Path::new("/fixture/incoming/Jcode.app/Contents/MacOS/jcode");
    let old = Path::new("/fixture/Applications/Jcode.app/Contents/MacOS/jcode");
    let mut rounds = std::collections::VecDeque::from([
        vec![bundle_bridge(77, old, "0x777")],
        vec![bundle_bridge(78, old, "0x778")],
        vec![bundle_bridge(88, target, "0x888")],
    ]);
    let mut retired = Vec::new();
    retire_until_settled(
        || Ok(rounds.pop_front().unwrap_or_default()),
        target,
        |bridge| {
            retired.push(bridge.pid);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(retired, vec![77, 78]);

    let error = retire_until_settled(
        || Ok(vec![bundle_bridge(79, old, "0x779")]),
        target,
        |_| Ok(()),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("foreign bridge 79"), "{error}");
}

#[test]
fn successor_on_the_listener_path_waits_for_the_discovered_bridge_to_drain() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("jcode-api.sock");
    // The discovered bridge withdrew and a client bound a successor.
    let successor = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let (process, _) = fake_bridge(&[], false);
    let changed = jcode_sdk::bundle_bridge::retire_bridge_if_pid(
        &socket,
        std::process::id() + 1,
        Duration::from_secs(1),
    )
    .unwrap_err();
    drop(successor);
    for exit_at in [Some(Duration::from_millis(300)), None] {
        let mut fake = FakeBridge {
            request: Some(changed.clone()),
            exit_at,
            ..fake_bridge(&[], false).1
        };
        let result = retire_with_fallback(&process, &mut fake);
        if exit_at.is_some() {
            result.unwrap();
        } else {
            let failure = format!("{:#}", result.unwrap_err());
            assert!(failure.contains("foreign bridge 77"), "{failure}");
        }
        assert!(
            fake.signals.is_empty(),
            "a withdrawn bridge is never signalled"
        );
    }
}

#[test]
fn private_seat_listener_does_not_enter_shared_rollout_census() {
    exercise_live_desktop_connection(BridgeFixture::PrivateSeat);
}

#[derive(PartialEq, Eq)]
enum BridgeFixture {
    Bundle,
    ForeignShared,
    PrivateSeat,
}

fn exercise_live_desktop_connection(role: BridgeFixture) {
    // The fixture hands a private JCODE_HOME to its child, so it serializes
    // with every test that reads or swaps the process home.
    let _env = crate::storage::lock_test_env();
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("Jcode.app");
    let macos = app.join("Contents/MacOS");
    let runtime = dir.path().join("runtime");
    let home = dir.path().join("home with space");
    let private_root = dir.path().join("jc-seat-fixture");
    let socket = if role == BridgeFixture::PrivateSeat {
        std::fs::create_dir(&private_root).unwrap();
        private_root.join("api.sock")
    } else {
        runtime.join("jcode-api.sock")
    };
    std::fs::create_dir_all(&macos).unwrap();
    std::fs::create_dir_all(&runtime).unwrap();
    let seat_state = home.join("seat-state");
    std::fs::create_dir_all(&seat_state).unwrap();
    let shared_state = home.join("shared-state");
    std::fs::create_dir_all(&shared_state).unwrap();
    let source = dir.path().join("fixture.c");
    std::fs::write(&source, r#"
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>
#include <stdlib.h>
#include <stdio.h>
#include <string.h>
int main(int argc, char **argv) {
    if (argc == 3) {
        int fd = socket(AF_UNIX, SOCK_STREAM, 0);
        struct sockaddr_un addr = {0}; addr.sun_family = AF_UNIX;
        snprintf(addr.sun_path, sizeof(addr.sun_path), "%s", getenv("BRIDGE_SOCKET"));
        if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) || listen(fd, 1)) return 2;
        if (accept(fd, NULL, NULL) < 0) return 4;
        for (;;) pause();
    }
    pid_t child = fork();
    if (child == 0) {
        const char *bridge = getenv("BRIDGE_EXE");
        if (getenv("STANDALONE")) execl(bridge, bridge, getenv("BRIDGE_SOCKET"), "/fixture/jcode.sock", NULL);
        else execl(bridge, bridge, "--no-update", "api-bridge", NULL);
        _exit(6);
    }
    int client = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un addr = {0}; addr.sun_family = AF_UNIX;
    snprintf(addr.sun_path, sizeof(addr.sun_path), "%s", getenv("BRIDGE_SOCKET"));
    for (int i = 0; connect(client, (struct sockaddr *)&addr, sizeof(addr)) != 0; i++) {
        if (i == 100) return 5;
        usleep(10000);
    }
    FILE *file = fopen(getenv("BRIDGE_PID"), "w"); if (!file) return 3;
    fprintf(file, "%d", child); fclose(file); waitpid(child, NULL, 0); return 0;
}
"#).unwrap();
    let desktop = macos.join("jcode-desktop");
    let bridge = match role {
        BridgeFixture::PrivateSeat => macos.join("jcode-harness-api-bridge"),
        BridgeFixture::ForeignShared => {
            let backup = dir.path().join("Backup.app/Contents/MacOS");
            std::fs::create_dir_all(&backup).unwrap();
            backup.join("jcode-harness-api-bridge")
        }
        BridgeFixture::Bundle => macos.join("jcode"),
    };
    assert!(
        Command::new("cc")
            .arg(&source)
            .arg("-o")
            .arg(&desktop)
            .status()
            .unwrap()
            .success()
    );
    std::fs::copy(&desktop, &bridge).unwrap();
    let pidfile = dir.path().join("pid");
    let mut launch = Command::new(&desktop);
    launch.env_remove("STANDALONE");
    if role != BridgeFixture::Bundle {
        launch.env("STANDALONE", "1");
    }
    let mut parent = launch
        .env("HOME", &home)
        .env("JCODE_HOME", &seat_state)
        .env("JCODE_TEST_SESSION", "1")
        .env("JCODE_RUNTIME_DIR", &runtime)
        .env("BRIDGE_EXE", &bridge)
        .env("BRIDGE_SOCKET", &socket)
        .env("BRIDGE_PID", &pidfile)
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let result = loop {
        if let Ok(pid) = std::fs::read_to_string(&pidfile)
            .unwrap_or_default()
            .parse::<u32>()
            && process_has_user_environment(pid, &home, &runtime).unwrap_or(false)
            && let (Ok(desktop_sockets), Ok(bridge_sockets)) =
                (unix_sockets(parent.id()), unix_sockets(pid))
        {
            assert!(
                !only_listener(&bridge_sockets, &socket),
                "accepted Desktop connection must not look idle"
            );
            if role == BridgeFixture::PrivateSeat {
                break user_bridge_processes_with_state(&home, &runtime, &shared_state)
                    .map(|bridges| bridges.iter().all(|bridge| bridge.pid != pid));
            }
            let bridges = match user_bridge_processes_with_state(&home, &runtime, &shared_state) {
                Ok(bridges) => bridges,
                Err(error) => break Err(error),
            };
            match verify_desktop_connections(
                &[desktop_sockets],
                &bridges,
                &app.join("Contents/MacOS/jcode"),
                &socket,
            ) {
                Ok(true) => break Ok(true),
                Err(error) => break Err(error),
                _ => {}
            }
        }
        if std::time::Instant::now() >= deadline {
            break Ok(false);
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if let Ok(pid) = std::fs::read_to_string(&pidfile)
        .unwrap_or_default()
        .parse::<i32>()
    {
        let _ = jcode_sys::kill(pid, libc::SIGTERM);
    } else {
        let _ = parent.kill();
    }
    let _ = parent.wait();
    if role == BridgeFixture::PrivateSeat {
        assert!(result.unwrap(), "private seat bridge entered shared census");
    } else if role == BridgeFixture::ForeignShared {
        let error = format!("{:#}", result.unwrap_err());
        assert!(
            error.contains("Desktop is connected to foreign bridge"),
            "foreign shared bridge was not identified: {error}"
        );
    } else {
        assert!(
            result.unwrap(),
            "Desktop connection to own bridge not observed"
        );
    }
}
