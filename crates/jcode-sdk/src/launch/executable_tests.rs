use super::*;

#[cfg(unix)]
#[test]
fn existing_unidentified_bundle_bridge_is_not_reused() {
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};
    let root = tempfile::tempdir().unwrap();
    let binary = root.path().join("jcode");
    fs::write(
        &binary,
        "#!/bin/sh\nprintf '%s' '{\"version\":\"test\",\"git_hash\":\"abcdef123\"}'\n",
    )
    .unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let api = root.path().join("old.sock");
    let listener = UnixListener::bind(&api).unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            if let Ok((mut stream, _)) = listener.accept() {
                use std::io::Write;
                let _ = stream.write_all(b"{\"v\":1,\"reply_to\":1,\"ev\":\"hello_ok\",\"version\":1,\"server\":\"old\",\"capabilities\":[]}\n");
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let result = ensure_runtime(
        &LaunchOptions {
            binary: Some(binary),
            api_socket: Some(api),
            start_timeout: Duration::from_millis(100),
            ..Default::default()
        },
        &|_| {},
    );
    server.join().unwrap();
    assert!(
        result.is_err(),
        "an accepting socket is not bundle identity evidence"
    );
}

#[cfg(unix)]
#[test]
fn existing_bridge_with_previous_build_hash_is_retired_before_reuse() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};
    let root = tempfile::tempdir().unwrap();
    let binary = root.path().join("jcode");
    fs::write(
        &binary,
        "#!/bin/sh\nprintf '%s' '{\"version\":\"test\",\"git_hash\":\"abcdef123\"}'\n",
    )
    .unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let api = root.path().join("api.sock");
    let listener = UnixListener::bind(&api).unwrap();
    listener.set_nonblocking(true).unwrap();
    let identity_path = binary.clone();
    let server = std::thread::spawn(move || {
        let mut requests = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut line = String::new();
                BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                requests.push(request["req"].as_str().unwrap().to_owned());
                let reply = if request["req"] == "retire_bridge" {
                    serde_json::json!({"v":1,"reply_to":1,"ev":"bridge_retiring"})
                } else {
                    serde_json::json!({"v":1,"reply_to":1,"ev":"hello_ok","version":1,
                        "runtime_identity":{"pid":std::process::id(),"binary_path":identity_path,
                            "git_hash":"987654321","generation":1},
                        "capabilities":crate::bundle_bridge::BUNDLE_BRIDGE_CAPABILITIES})
                };
                writeln!(stream, "{reply}").unwrap();
                if requests.last().unwrap() == "retire_bridge" {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        requests
    });
    let result = ensure_runtime(
        &LaunchOptions {
            binary: Some(binary),
            api_socket: Some(api),
            start_timeout: Duration::from_millis(100),
            ..Default::default()
        },
        &|_| {},
    );
    assert!(result.is_err(), "same path is not the expected build");
    assert_eq!(server.join().unwrap(), ["hello", "retire_bridge"]);
}

#[cfg(unix)]
#[test]
fn menubar_check_uses_the_packaged_companion_in_probe_mode() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let binary = root.path().join("Jcode Desktop.app/Contents/MacOS/jcode");
    fs::create_dir_all(binary.parent().unwrap()).unwrap();
    fs::write(&binary, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\n").unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(check_menubar(&binary).unwrap().success());
    assert_eq!(
        fs::read_to_string(binary.with_extension("args")).unwrap(),
        "--no-selfdev\n--no-update\nmenubar\n--ensure\n"
    );
}

#[test]
fn selected_runtime_bridge_wins_over_stale_standalone() {
    let root = tempfile::tempdir().unwrap();
    let runtime = root.path().join("jcode");
    let standalone = root.path().join("jcode-harness-api-bridge");
    fs::write(&standalone, b"obsolete bridge").unwrap();
    // An explicit command can also be a bare name resolved through PATH.
    assert_eq!(
        shared_bridge_launch(&runtime, &standalone, true, true),
        (runtime.as_path(), &["api-bridge"][..])
    );
    fs::write(&runtime, b"current runtime").unwrap();
    assert_eq!(
        shared_bridge_launch(&runtime, &standalone, false, true),
        (runtime.as_path(), &["api-bridge"][..])
    );
}

/// Regression: Desktop 0.6.6-beta.12 on Windows launched `jcode.exe
/// api-bridge`, a subcommand that build does not have, and timed out
/// waiting for the API pipe with the working standalone bridge beside it.
#[test]
fn standalone_bridge_is_used_where_the_cli_cannot_serve_one() {
    let root = tempfile::tempdir().unwrap();
    let runtime = root.path().join("jcode");
    let standalone = root.path().join("jcode-harness-api-bridge");
    fs::write(&runtime, b"runtime without api-bridge").unwrap();
    fs::write(&standalone, b"packaged bridge").unwrap();
    for explicit_runtime in [true, false] {
        assert_eq!(
            shared_bridge_launch(&runtime, &standalone, explicit_runtime, false),
            (standalone.as_path(), &[][..])
        );
    }
    fs::remove_file(&standalone).unwrap();
    assert_eq!(
        shared_bridge_launch(&runtime, &standalone, true, false),
        (runtime.as_path(), &["api-bridge"][..])
    );
}

#[test]
fn standalone_only_bundle_and_path_runtime_remain_supported() {
    let root = tempfile::tempdir().unwrap();
    let runtime = root.path().join("jcode");
    let standalone = root.path().join("jcode-harness-api-bridge");
    assert_eq!(
        shared_bridge_launch(&runtime, &standalone, false, true),
        (runtime.as_path(), &["api-bridge"][..])
    );
    fs::write(&standalone, b"standalone-only bundle").unwrap();
    assert_eq!(
        shared_bridge_launch(&runtime, &standalone, false, true),
        (standalone.as_path(), &[][..])
    );
}

#[test]
fn sibling_executable_uses_platform_suffix_in_bundle_with_spaces() {
    let root = tempfile::tempdir().unwrap();
    let bundle = root.path().join("Jcode package with spaces 雪");
    fs::create_dir(&bundle).unwrap();
    let current = bundle.join(format!("jcode-desktop{}", std::env::consts::EXE_SUFFIX));
    for name in ["jcode", "jcode-harness-api-bridge"] {
        let companion = bundle.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        fs::write(&companion, b"test executable").unwrap();
        assert_eq!(sibling_exe_next_to(Some(&current), name), companion);
    }
}

#[test]
fn sibling_executable_fallback_uses_platform_suffix() {
    let root = tempfile::tempdir().unwrap();
    let current = root.path().join("jcode-desktop");
    for name in ["jcode", "jcode-harness-api-bridge"] {
        let expected = PathBuf::from(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        assert_eq!(sibling_exe_next_to(None, name), expected);
        assert_eq!(sibling_exe_next_to(Some(&current), name), expected);
        fs::create_dir(root.path().join(&expected)).unwrap();
        assert_eq!(sibling_exe_next_to(Some(&current), name), expected);
    }
}
