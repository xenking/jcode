use super::super::tests::only_reply_event;
use super::*;
use jcode_harness_api::SESSION_GIT_HEAD;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{cell::Cell, fs, os::unix::fs::symlink};

mod controls;
mod owner;

fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}

#[test]
fn confirmed_session_checks_git_and_edit_grants_separately() {
    let key = "JCODE_TEST_WORKSPACE_CAPS";
    if let Ok(mode) = jcode_env::var(key) {
        let root = std::env::current_dir().unwrap().join("repo");
        let record = std::env::current_dir()
            .unwrap()
            .join("home/sessions/s1.json");
        let git = root.join(".git");
        let file = root.join("source.rs");
        let mut caps = vec![];
        BridgeState::default().workspace_capabilities(&mut caps);
        let git_ok = mode.contains("git");
        let edit_ok = mode.contains("edit");
        assert_eq!(caps.contains(&SESSION_GIT_HEAD.into()), git_ok);
        assert_eq!(caps.contains(&SESSION_FILE_REPLACE.into()), edit_ok);
        let mut state = BridgeState::default();
        let head = json!({"req":"session_git_head","id":2,"session_id":"s1"});
        let probe = json!({"req":"replace_session_file","id":3,"session_id":"s1","path":"source.rs","expected_sha256":digest("initial")});
        let mut save = probe.clone();
        save["content"] = json!("saved");
        let request = |state: &mut BridgeState, req: &Value| {
            only_reply_event(state.api_request_to_legacy(req))
        };
        let denied = |state: &mut BridgeState, req: &Value| {
            assert!(matches!(request(state, req), ApiEvent::Error { .. }))
        };
        for req in [&head, &save] {
            denied(&mut state, req);
            state.session_id = Some("other".into());
            denied(&mut state, req);
            state.session_id = Some("s1".into());
            state.pending_attach_id = Some((1, 2, None));
            denied(&mut state, req);
            state.pending_attach_id = None;
            state.session_id = None;
        }
        state.session_id = Some("s1".into());
        let valid_record = fs::read(&record).unwrap();
        fs::write(&record, b"{").unwrap();
        denied(&mut state, &head);
        denied(&mut state, &save);
        assert_eq!(fs::read_to_string(&file).unwrap(), "initial");
        fs::write(&record, valid_record).unwrap();
        if git_ok {
            let branch = request(&mut state, &head);
            assert!(
                matches!(&branch, ApiEvent::SessionGitHead{branch:Some(name),head,..} if name=="feature/demo" && *head=="a".repeat(40)),
                "{branch:?}"
            );
            let leaf = git.join("refs/heads/feature/demo");
            let spare = root.join("loose");
            fs::rename(&leaf, &spare).unwrap();
            symlink(&spare, &leaf).unwrap();
            denied(&mut state, &head);
            fs::remove_file(&leaf).unwrap();
            fs::hard_link(&spare, &leaf).unwrap();
            denied(&mut state, &head);
            fs::write(git.join("HEAD"), "ref: refs/heads/../outside").unwrap();
            denied(&mut state, &head);
            fs::write(git.join("HEAD"), "d".repeat(40)).unwrap();
            assert!(
                matches!(request(&mut state, &head), ApiEvent::SessionGitHead{branch:None,head,..} if head=="d".repeat(40))
            );
        } else {
            denied(&mut state, &head);
        }
        if edit_ok {
            let dry = request(&mut state, &probe);
            assert!(matches!(dry, ApiEvent::Ok), "{dry:?}");
            assert_eq!(fs::read_to_string(&file).unwrap(), "initial");
            symlink(&file, root.join("link")).unwrap();
            for path in [
                ".git/HEAD",
                "../file",
                "/file",
                "link",
                "nested/../source.rs",
                "missing",
            ] {
                let mut invalid = save.clone();
                invalid["path"] = json!(path);
                denied(&mut state, &invalid);
            }
            fs::hard_link(&file, root.join("hard")).unwrap();
            denied(&mut state, &save);
            fs::remove_file(root.join("hard")).unwrap();
            fs::write(
                &record,
                json!({"id":"s1","working_dir":root,"tool_allowlist":["read"]}).to_string(),
            )
            .unwrap();
            denied(&mut state, &save);
            fs::write(&record, json!({"id":"s1","working_dir":root}).to_string()).unwrap();
            assert!(matches!(request(&mut state, &save), ApiEvent::Ok));
            denied(&mut state, &save);
            assert_eq!(fs::read_to_string(&file).unwrap(), "saved");
        } else {
            denied(&mut state, &probe);
            denied(&mut state, &save);
            assert_eq!(fs::read_to_string(&file).unwrap(), "initial");
        }
        fs::write(
            &record,
            json!({"id":"other","working_dir":root}).to_string(),
        )
        .unwrap();
        denied(&mut state, &head);
        denied(&mut state, &save);
        fs::write(&record, json!({"id":"s1","working_dir":root}).to_string()).unwrap();
        fs::rename(&root, root.with_file_name("other")).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(&file, "initial").unwrap();
        denied(&mut state, &head);
        denied(&mut state, &save);
        return;
    }
    for mode in ["disabled", "git", "edit", "git+edit", "denied", "implicit"] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let home = dir.join("home");
        let root = dir.join("repo");
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::create_dir_all(root.join(".git/refs/heads/feature")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/feature/demo\n").unwrap();
        fs::write(root.join(".git/refs/heads/feature/demo"), "a".repeat(40)).unwrap();
        fs::write(root.join("source.rs"), "initial").unwrap();
        fs::write(
            home.join("sessions/s1.json"),
            json!({"id":"s1","working_dir":root}).to_string(),
        )
        .unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .env_clear()
            .current_dir(&dir)
            .env(key, mode)
            .envs([
                ("JCODE_HOME", home.as_path()),
                ("HOME", home.as_path()),
                ("TMPDIR", dir.as_path()),
            ])
            .env("JCODE_TEST_SESSION", "1")
            .args(["--exact", std::thread::current().name().unwrap()]);
        if mode == "implicit" {
            let fallback = home.join(".jcode/sessions");
            fs::create_dir_all(&fallback).unwrap();
            fs::copy(home.join("sessions/s1.json"), fallback.join("s1.json")).unwrap();
            command.env_remove("JCODE_HOME");
        }
        for name in ["git", "edit"] {
            if mode.contains(name) || matches!(mode, "denied" | "implicit") {
                let prefix = format!("JCODE_HARNESS_{}", name.to_uppercase());
                command
                    .env(
                        format!("{prefix}_SESSION"),
                        if mode == "denied" { "other" } else { "s1" },
                    )
                    .env(format!("{prefix}_ROOT"), &root);
            }
        }
        let result = command.output().unwrap();
        assert!(
            result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{mode} {result:?}"
        );
    }
}

#[test]
fn replacement_rechecks_revision_permissions_parent_and_file_before_commit() {
    let base = tempfile::tempdir().unwrap();
    let dir = base.path();
    fs::create_dir(dir.join("src")).unwrap();
    let root = fs::File::open(dir).unwrap();
    let file = dir.join("src/main.rs");
    fs::write(&file, "before").unwrap();
    let replace = |check: &dyn Fn() -> bool| {
        replace::verify_or_replace(
            &root,
            "src/main.rs",
            &digest("before"),
            Some("after"),
            || {
                anyhow::ensure!(check(), "Session changed");
                Ok(())
            },
        )
    };
    let enabled = Cell::new(true);
    assert!(replace(&|| enabled.replace(false)).is_err());
    assert_eq!(fs::read_to_string(&file).unwrap(), "before");
    assert_eq!(fs::read_dir(dir.join("src")).unwrap().count(), 1);
    assert!(
        replace(&|| {
            fs::write(&file, "external").unwrap();
            true
        })
        .is_err()
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "external");
    fs::write(&file, "before").unwrap();
    let moved = Cell::new(false);
    assert!(
        replace(&|| {
            if !moved.replace(true) {
                fs::rename(dir.join("src"), dir.join("old")).unwrap();
                fs::create_dir(dir.join("src")).unwrap();
                fs::write(&file, "before").unwrap();
            }
            true
        })
        .is_err()
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "before");
    assert_eq!(
        fs::read_to_string(dir.join("old/main.rs")).unwrap(),
        "before"
    );
    assert_eq!(fs::read_dir(dir.join("old")).unwrap().count(), 1);
}

#[test]
fn aborted_edit_does_not_remove_a_substituted_temporary_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let root = fs::File::open(dir).unwrap();
    let file = dir.join("source");
    fs::write(&file, "before").unwrap();
    let first = Cell::new(true);
    let result =
        replace::verify_or_replace(&root, "source", &digest("before"), Some("after"), || {
            if first.replace(false) {
                return Ok(());
            }
            let temp = fs::read_dir(dir)?
                .collect::<std::io::Result<Vec<_>>>()?
                .into_iter()
                .find(|entry| {
                    entry
                        .file_name()
                        .as_encoded_bytes()
                        .starts_with(b".harness-")
                })
                .unwrap()
                .path();
            fs::rename(&temp, dir.join("moved"))?;
            fs::write(&temp, "other")?;
            anyhow::bail!("Session changed")
        });
    let error = result.unwrap_err();
    assert_eq!(error.to_string(), "Temporary file cleanup failed");
    assert_eq!(error.root_cause().to_string(), "Session changed");
    assert_eq!(fs::read_to_string(file).unwrap(), "before");
    assert_eq!(fs::read_to_string(dir.join("moved")).unwrap(), "after");
    assert_eq!(fs::read_dir(dir).unwrap().count(), 3);
}
