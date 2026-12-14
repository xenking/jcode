use super::*;
use std::{fs, io::Write, process::Command};

const CHILD: &str = "JCODE_USAGE_STATS_TEST_CHILD";
const WRITES: u64 = 32;

#[test]
fn local_usage_stats_writer_process() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    for _ in 0..WRITES {
        record(Kind::ToolCall, "read", Surface::Headless);
    }
}

fn writer(home: &std::path::Path, is_test_session: bool) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "local_usage::tests::local_usage_stats_writer_process",
        ])
        .env(CHILD, "1")
        .env("JCODE_HOME", home)
        .env(
            "JCODE_TEST_SESSION",
            if is_test_session { "1" } else { "0" },
        );
    command
}

#[test]
fn local_usage_stats_concurrent_writers_and_tail_recovery() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("usage/events.jsonl");
    let mut first = writer(home.path(), false).spawn().unwrap();
    let mut second = writer(home.path(), false).spawn().unwrap();
    for process in [&mut first, &mut second] {
        assert!(process.wait().unwrap().success());
    }
    let count = || {
        let mut count = 0;
        journal::visit(&path, |event| {
            assert_eq!(event.kind, Kind::ToolCall);
            assert_eq!(event.name, "read");
            count += 1;
        })
        .unwrap();
        count
    };
    assert_eq!(count(), WRITES * 2);

    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"kind\":\"tool_call\"")
        .unwrap();
    assert_eq!(count(), WRITES * 2);
    assert!(writer(home.path(), false).status().unwrap().success());
    assert_eq!(count(), WRITES * 3);
}

#[test]
fn local_usage_stats_does_not_create_a_journal_when_disabled_or_in_test_session() {
    let home = tempfile::tempdir().unwrap();
    assert!(writer(home.path(), true).status().unwrap().success());
    assert!(!home.path().join("usage").exists());
    fs::write(
        home.path().join("config.toml"),
        "[usage_stats]\nenabled = false\n",
    )
    .unwrap();
    assert!(writer(home.path(), false).status().unwrap().success());
    assert!(!home.path().join("usage").exists());
}

#[test]
fn local_usage_stats_has_no_network_clients() {
    let source = [
        include_str!("../local_usage.rs"),
        include_str!("journal.rs"),
        include_str!("../runtime_activity/surface.rs"),
    ]
    .join("\n");
    for network in [
        "std::net",
        "std::process",
        "tokio::process",
        "tokio::net",
        "reqwest",
        "hyper",
        "ureq",
        "TcpStream",
        "UdpSocket",
        "WebSocket",
        "telemetry",
        "http://",
        "https://",
    ] {
        assert!(
            !source.contains(network),
            "usage journal must not use {network}"
        );
    }
}
