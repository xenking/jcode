use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};

fn report(home: &Path, since: Option<&str>) -> Vec<Value> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_jcode"));
    command
        .env_clear()
        .env("HOME", home)
        .env("JCODE_HOME", home)
        .env("JCODE_TEST_SESSION", "1")
        .current_dir(home)
        .args(["usage-stats", "--json"]);
    if let Some(since) = since {
        command.args(["--since", since]);
    }
    let result = command.output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

#[test]
fn local_usage_stats_reports_unused_commands_and_skills_offline() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let skill = home.join("skills/usage-idle-probe");
    fs::create_dir_all(&skill).unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\nname: usage-idle-probe\ndescription: Never used\n---\nA fixture.\n",
    )
    .unwrap();
    let unused = |name: &str, kind: &str| json!({"kind": kind, "name": name, "count": 0, "first_seen": null, "last_used": null});
    let empty = report(home, None);
    assert!(empty.contains(&unused("help", "slash_command")));
    assert!(empty.contains(&unused("usage-idle-probe", "skill_load")));
    assert!(empty.contains(&unused("usage-idle-probe", "skill_activation")));
    assert!(!home.join("usage").exists());
    assert!(!home.join("logs").exists());

    fs::create_dir(home.join("usage")).unwrap();
    let old = json!({"kind":"slash_command", "name":"help", "timestamp":"2026-12-01T12:01:00Z", "surface":"tui"});
    let new = json!({"kind":"slash_command", "name":"help", "timestamp":"2026-12-02T09:01:00Z", "surface":"tui"});
    fs::write(home.join("usage/events.jsonl"), format!("{new}\n{old}\n")).unwrap();
    let help_row = |rows: Vec<Value>| {
        rows.into_iter()
            .find(|row| row["name"] == "help" && row["kind"] == "slash_command")
            .unwrap()
    };
    assert_eq!(
        help_row(report(home, None)),
        json!({"kind":"slash_command", "name":"help", "count":2, "first_seen":"2026-12-01T12:01:00Z", "last_used":"2026-12-02T09:01:00Z"})
    );
    let filtered = report(home, Some("2026-12-02"));
    assert!(filtered.contains(&unused("usage-idle-probe", "skill_load")));
    assert_eq!(
        help_row(filtered),
        json!({"kind":"slash_command", "name":"help", "count":1, "first_seen":"2026-12-02T09:01:00Z", "last_used":"2026-12-02T09:01:00Z"})
    );
}
