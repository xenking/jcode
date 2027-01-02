use super::*;
use jcode_harness_api::{SESSION_GIT_INDEX, SESSION_GIT_VIEW, SessionGitResult};
use std::{path::Path, process::Command};

const MODE: &str = "JCODE_TEST_GIT_CONTROLS";
const FILE: &str = "--notes [1].txt";

pub(super) fn fixture(repo: &Path, temp: &Path) -> String {
    let git = |args: &[&str]| {
        let out = Command::new("/usr/bin/git")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    fs::create_dir(repo).unwrap();
    git(&["init", "-q", "--template="]);
    fs::write(repo.join(FILE), "base\n").unwrap();
    fs::write(repo.join(".env.local"), "private-base\n").unwrap();
    fs::write(
        repo.join(".gitattributes"),
        "*.txt filter=blocked diff=blocked\n",
    )
    .unwrap();
    git(&["add", "--", "."]);
    let tree = git(&["write-tree"]);
    let author = "Fixture <fixture@example.invalid> 1 +0000";
    let input = temp.join("fixture");
    fs::write(
        &input,
        format!("tree {tree}\nauthor {author}\ncommitter {author}\n\nfixture\n"),
    )
    .unwrap();
    let head = git(&["hash-object", "-w", "-t", "commit", input.to_str().unwrap()]);
    fs::write(repo.join(".git/HEAD"), "ref: refs/heads/test\n").unwrap();
    fs::write(repo.join(".git/refs/heads/test"), format!("{head}\n")).unwrap();
    fs::write(repo.join("local.pem"), "private-index\n").unwrap();
    git(&["pack-refs", "--all"]);
    assert!(!repo.join(".git/refs/heads/test").exists());
    git(&["add", "--", "local.pem"]);
    fs::write(repo.join(".env.local"), "private-worktree\n").unwrap();
    fs::create_dir_all(repo.join(".git/info")).unwrap();
    fs::write(repo.join(".git/info/exclude"), "excluded.txt\n").unwrap();
    fs::write(repo.join("excluded.txt"), "private-local\n").unwrap();
    fs::write(repo.join(".git/config"),
        "[filter \"blocked\"]\nrequired = true\nclean = /nonexistent/clean\n[diff \"blocked\"]\ntextconv = /nonexistent/textconv\n[core]\nfsmonitor = /nonexistent/fsmonitor\n").unwrap();
    fs::write(repo.join(FILE), "changed\n").unwrap();
    fs::write(repo.join("*.txt"), "literal\n").unwrap();
    fs::write(repo.join("other.txt"), "other\n").unwrap();
    head
}

#[test]
fn session_git_requires_opt_in_and_rechecks_the_exact_change() {
    if let Ok(mode) = jcode_env::var(MODE) {
        exercise(&mode);
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    let repo = dir.join("repo");
    let home = dir.join("home");
    let head = fixture(&repo, &dir);
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join(".gitconfig"), "[include]\npath=shared.config\n").unwrap();
    fs::write(
        home.join("shared.config"),
        "[core]\nexcludesFile=../home/global.ignore\nattributesFile=~/global.attributes\n",
    )
    .unwrap();
    fs::write(home.join("global.ignore"), "ignored.txt\n").unwrap();
    fs::write(home.join("global.attributes"), "*.dat filter=lfs\n").unwrap();
    fs::write(repo.join("ignored.txt"), "private-ignored\n").unwrap();
    fs::create_dir_all(home.join("sessions")).unwrap();
    fs::write(
        home.join("sessions/s1.json"),
        json!({"id":"s1","working_dir":repo}).to_string(),
    )
    .unwrap();
    for mode in ["unset", "", "invalid", "view", "index"] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .env_clear()
            .current_dir(&dir)
            .env(MODE, mode)
            .env("JCODE_TEST_SESSION", "1")
            .env("JCODE_TEST_GIT_HEAD", &head)
            .envs([
                ("JCODE_HOME", home.as_path()),
                ("HOME", home.as_path()),
                ("TMPDIR", dir.as_path()),
            ])
            .env("JCODE_HARNESS_GIT_ROOT", &repo)
            .env("JCODE_HARNESS_GIT_SESSION", "s1")
            .env("GIT_DIR", dir.join("absent"))
            .env("GIT_INDEX_FILE", dir.join("wrong-index"))
            .args(["--exact", std::thread::current().name().unwrap()]);
        if mode != "unset" {
            command.env("JCODE_HARNESS_GIT_MODE", mode);
        }
        let result = command.output().unwrap();
        assert!(
            result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{mode}: {result:?}"
        );
    }
}

fn request(state: &mut BridgeState, action: &Value) -> ApiEvent {
    only_reply_event(state.api_request_to_legacy(&json!({
        "id":7,"req":"session_git","session_id":"s1","action":action
    })))
}

fn rejected(state: &mut BridgeState, action: &Value) {
    let ApiEvent::Error { message, .. } = request(state, action) else {
        panic!("unexpected Git access")
    };
    assert!(!message.contains(FILE) && !message.contains("fatal:"));
}

fn exercise(mode: &str) {
    let dir = std::env::current_dir().unwrap();
    let repo = dir.join("repo");
    let index = repo.join(".git/index");
    let original = fs::read(&index).unwrap();
    let head = jcode_env::var("JCODE_TEST_GIT_HEAD").unwrap();
    let view = matches!(mode, "view" | "index");
    let mut caps = Vec::new();
    BridgeState::default().workspace_capabilities(&mut caps);
    assert!(caps.contains(&SESSION_GIT_HEAD.into()));
    assert_eq!(caps.contains(&SESSION_GIT_VIEW.into()), view);
    assert_eq!(caps.contains(&SESSION_GIT_INDEX.into()), mode == "index");
    let mut state = BridgeState::default();
    let status = json!({"kind":"status"});
    let stage = json!({"kind":"stage", "path":FILE, "status":" M", "expected_head":head});
    let diff = |path: &str, staged: bool| json!({"kind":"diff","path":path,"staged":staged,"expected_head":head});
    for action in [&stage, &status] {
        state.session_id = Some("other".into());
        rejected(&mut state, action);
        state.session_id = Some("s1".into());
        state.pending_attach_id = Some((2, 7, None));
        rejected(&mut state, action);
        state.pending_attach_id = None;
    }
    if mode != "index" {
        rejected(&mut state, &stage);
    }
    if !view {
        rejected(&mut state, &status);
        rejected(&mut state, &diff("", false));
        return;
    }
    let ApiEvent::SessionGit {
        result:
            SessionGitResult::Status {
                branch,
                head: oid,
                omitted: 0,
                changes,
            },
        ..
    } = request(&mut state, &status)
    else {
        panic!("no status")
    };
    assert_eq!(branch.as_deref(), Some("test"));
    assert_eq!(oid, head);
    assert!(changes.iter().any(|c| c.path == FILE && c.status == " M"));
    assert_eq!(changes.len(), 3);
    for (path, staged, kind, xy) in [
        (".env.local", false, "stage", " M"),
        ("local.pem", true, "unstage", "A "),
        ("excluded.txt", false, "stage", "??"),
    ] {
        assert!(!changes.iter().any(|c| c.path == path));
        rejected(&mut state, &diff(path, staged));
        rejected(
            &mut state,
            &json!({"kind":kind,"path":path,"status":xy,"expected_head":head}),
        );
    }
    let patch = |state: &mut BridgeState, path: &str, staged: bool| {
        let ApiEvent::SessionGit {
            result: SessionGitResult::Diff { patch, .. },
            ..
        } = request(state, &diff(path, staged))
        else {
            panic!("no patch")
        };
        patch
    };
    assert!(patch(&mut state, FILE, false).contains("+changed"));
    assert!(patch(&mut state, "*.txt", false).contains("+literal"));
    let aggregate = patch(&mut state, "", false);
    assert!(
        aggregate.contains("+changed")
            && !aggregate.contains("+literal")
            && !aggregate.contains("private-")
    );
    assert!(patch(&mut state, "", true).is_empty());
    rejected(&mut state, &diff("../fixture", false));
    rejected(&mut state, &diff(FILE, true));
    rejected(&mut state, &json!({"kind":"status","args":["push"]}));
    let mut stale = stage.clone();
    stale["expected_head"] = json!("f".repeat(40));
    rejected(&mut state, &stale);
    stale = stage.clone();
    stale["status"] = json!("??");
    rejected(&mut state, &stale);
    assert_eq!(fs::read(&index).unwrap(), original);
    if mode != "index" {
        return;
    }

    let record = dir.join("home/sessions/s1.json");
    for policy in [
        json!({"tool_allowlist":["read"]}),
        json!({"tool_allowlist":["edit"]}),
    ] {
        let mut value = policy;
        value["working_dir"] = json!(repo);
        value["id"] = json!("s1");
        fs::write(&record, value.to_string()).unwrap();
        rejected(&mut state, &stage);
    }
    assert_eq!(fs::read(&index).unwrap(), original);
    fs::write(
        &record,
        json!({"id":"s1","working_dir":repo,"tool_allowlist":["bash"]}).to_string(),
    )
    .unwrap();
    // The isolated Git process has no external filters. Never insert the
    // original content into the index when a clean driver is required.
    rejected(&mut state, &stage);
    fs::write(repo.join("image.dat"), "original").unwrap();
    let image = json!({"kind":"stage","path":"image.dat","status":"??","expected_head":head});
    rejected(&mut state, &image);
    fs::write(
        repo.join(".git/info/attributes"),
        "*.txt -filter\n*.dat filter=encrypt\n",
    )
    .unwrap();
    fs::write(dir.join("home/global.attributes"), "").unwrap();
    rejected(&mut state, &image);
    assert_eq!(fs::read(&index).unwrap(), original);
    let config = repo.join(".git/config");
    let before = fs::read(&config).unwrap();
    fs::write(&config, "[core]\nattributesFile = .local-attributes\n").unwrap();
    rejected(&mut state, &stage);
    fs::write(&config, "[include]\npath = local\n").unwrap();
    rejected(&mut state, &stage);
    // Compare raw index bytes, not trimmed diff text. The temporary
    // Git directory must retain local overrides over the user's defaults.
    let defaults = dir.join("home/.config/git");
    fs::create_dir_all(&defaults).unwrap();
    fs::write(defaults.join("ignore"), "no-defaults\n").unwrap();
    fs::write(defaults.join("attributes"), "no-defaults filter=custom\n").unwrap();
    for (name, global, option, bytes) in [
        (
            "no-defaults",
            "excludesFile =\nattributesFile =",
            "",
            "new\r\n",
        ),
        ("numeric", "autocrlf = 2", "", "new\n"),
        ("global", "autocrlf = input", "", "new\n"),
        ("local", "autocrlf = input", "autocrlf = true", "new\n"),
        ("keep", "autocrlf = input", "autocrlf = false", "new\r\n"),
        ("implicit", "autocrlf\nsafecrlf =\nfilemode", "", "new\n"),
        ("empty", "autocrlf =\nfilemode =", "", "new\r\n"),
        ("empty-local", "autocrlf", "autocrlf =", "new\r\n"),
    ] {
        fs::write(dir.join("home/.gitconfig"), format!("[core]\n{global}\n")).unwrap();
        fs::write(&config, format!("[core]\n{option}\n")).unwrap();
        fs::write(repo.join(name), "new\r\n").unwrap();
        let add = json!({"kind":"stage","path":name,"status":"??","expected_head":head});
        assert!(matches!(
            request(&mut state, &add),
            ApiEvent::SessionGit { .. }
        ));
        let blob = Command::new("/usr/bin/git")
            .current_dir(&repo)
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["cat-file", "blob", &format!(":{name}")])
            .output()
            .unwrap();
        assert!(blob.status.success());
        assert_eq!(blob.stdout, bytes.as_bytes(), "{name}");
        let undo = json!({"kind":"unstage","path":name,"status":"A ","expected_head":head});
        assert!(matches!(
            request(&mut state, &undo),
            ApiEvent::SessionGit { .. }
        ));
        fs::remove_file(repo.join(name)).unwrap();
    }
    fs::write(&config, before).unwrap();
    assert!(matches!(
        request(&mut state, &stage),
        ApiEvent::SessionGit { .. }
    ));
    assert_ne!(fs::read(&index).unwrap(), original);
    rejected(&mut state, &stage);
    assert!(patch(&mut state, FILE, true).contains("+changed"));
    let unstage = json!({"kind":"unstage","path":FILE,"status":"M ","expected_head":head});
    assert!(matches!(
        request(&mut state, &unstage),
        ApiEvent::SessionGit { .. }
    ));
    assert_eq!(fs::read_to_string(repo.join(FILE)).unwrap(), "changed\n");
    assert!(patch(&mut state, "", true).is_empty());
    let literal = json!({"kind":"stage","path":"*.txt","status":"??","expected_head":head});
    assert!(matches!(
        request(&mut state, &literal),
        ApiEvent::SessionGit { .. }
    ));
    let staged = patch(&mut state, "", true);
    assert!(
        staged.contains("+literal")
            && !staged.contains("+other")
            && !staged.contains("+changed")
            && !staged.contains("private-")
    );
    fs::write(repo.join("other.txt"), "-----BEGIN PRIVATE KEY-----").unwrap();
    rejected(&mut state, &diff("other.txt", false));
    let alternate = repo.join(".git/objects/info/alternates");
    fs::write(&alternate, "/missing\n").unwrap();
    rejected(&mut state, &status);
    fs::remove_file(alternate).unwrap();
    symlink(dir.join("fixture"), repo.join("alias")).unwrap();
    let ApiEvent::SessionGit {
        result:
            SessionGitResult::Status {
                changes,
                omitted: 1,
                ..
            },
        ..
    } = request(&mut state, &status)
    else {
        panic!("safe entries must stay visible")
    };
    assert!(changes.iter().any(|c| c.path == FILE));
    assert!(!changes.iter().any(|c| c.path == "alias"));
    rejected(&mut state, &diff("alias", false));
    fs::remove_file(repo.join("alias")).unwrap();
    fs::write(repo.join(".git/info/attributes"), "*.txt filter=blocked\n").unwrap();
    fs::remove_file(repo.join(FILE)).unwrap();
    let deleted = json!({"kind":"stage","path":FILE,"status":" D","expected_head":head});
    assert!(matches!(
        request(&mut state, &deleted),
        ApiEvent::SessionGit { .. }
    ));
    assert!(patch(&mut state, FILE, true).contains("deleted file"));
    fs::rename(&index, dir.join("moved")).unwrap();
    symlink(dir.join("moved"), &index).unwrap();
    rejected(&mut state, &stage);
    rejected(&mut state, &status);
}
