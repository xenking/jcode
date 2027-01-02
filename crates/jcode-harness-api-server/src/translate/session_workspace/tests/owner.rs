use super::*;
use crate::BridgeMode;
use jcode_harness_api::{SESSION_GIT_INDEX, SESSION_GIT_VIEW};
use std::process::Command;

fn attachment(mode: BridgeMode, id: &str, root: &Path) -> BridgeState {
    let mut bridge = BridgeState::default().with_transport(mode, None, false);
    bridge
        .session_dirs
        .insert(id.into(), root.display().to_string());
    bridge.confirm_session(id.into());
    bridge
}

fn call(state: &mut BridgeState, body: Value) -> ApiEvent {
    only_reply_event(state.api_request_to_legacy(&body))
}

fn replace(id: &str, content: &str) -> Value {
    json!({"req":"replace_session_file","id":4,"session_id":id,"path":"main.rs",
           "expected_sha256":digest("before"),"content":content})
}

fn git(id: &str, action: Value) -> Value {
    json!({"req":"session_git","id":5,"session_id":id,"action":action})
}

#[test]
fn owner_workspaces_are_scoped_to_confirmed_attachments() {
    const TEST: &str = "JCODE_TEST_OWNER_WORKSPACES";
    if jcode_env::var(TEST).is_err() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let home = dir.join("home");
        fs::create_dir_all(home.join("sessions")).unwrap();
        let result = Command::new(std::env::current_exe().unwrap())
            .env_clear()
            .current_dir(&dir)
            .envs([
                ("HOME", home.as_path()),
                ("JCODE_HOME", home.as_path()),
                ("TMPDIR", dir.as_path()),
            ])
            .env(TEST, "1")
            .env("JCODE_TEST_SESSION", "1")
            .args(["--exact", std::thread::current().name().unwrap()])
            .output()
            .unwrap();
        assert!(
            result.status.success() && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
            "{result:?}"
        );
        return;
    }
    let temp = std::env::current_dir().unwrap();
    let a = temp.join("first");
    let b = temp.join("second");
    let head = controls::fixture(&a, &temp);
    controls::fixture(&b, &temp);
    let record = |id: &str, root: &Path, read_only: bool| {
        fs::write(
            temp.join(format!("home/sessions/{id}.json")),
            json!({"id":id,"working_dir":root,"tool_allowlist": read_only.then_some(["read"])})
                .to_string(),
        )
        .unwrap()
    };
    for (id, root) in [("a", &a), ("b", &b)] {
        fs::write(root.join("main.rs"), "before").unwrap();
        record(id, root, false);
    }
    for mode in [
        BridgeMode::Standard,
        BridgeMode::LiveHandoff,
        BridgeMode::LocalSocket,
        BridgeMode::CleanupOnEof,
    ] {
        let mut state = attachment(mode, "a", &a);
        let mut caps = vec![];
        state.workspace_capabilities(&mut caps);
        assert!(caps.is_empty());
        assert!(matches!(
            call(&mut state, replace("a", "no")),
            ApiEvent::Error { .. }
        ));
    }
    project_mcp_requires_an_unrestricted_local_attachment(&a, &b, &record);
    let mut left = attachment(BridgeMode::OwnerDevice, "a", &a);
    let mut right = attachment(BridgeMode::OwnerDevice, "b", &b);
    let mut caps = vec![];
    left.workspace_capabilities(&mut caps);
    for cap in [
        SESSION_GIT_HEAD,
        SESSION_GIT_VIEW,
        SESSION_GIT_INDEX,
        SESSION_FILE_REPLACE,
    ] {
        assert!(caps.iter().any(|c| c == cap));
    }
    let status = |id| git(id, json!({"kind":"status"}));
    let stage = |id| {
        git(
            id,
            json!({"kind":"stage","path":"main.rs","status":"??","expected_head":head}),
        )
    };
    fs::remove_file(temp.join("home/sessions/a.json")).unwrap();
    assert!(matches!(
        call(&mut left, status("a")),
        ApiEvent::Error { .. }
    ));
    assert!(matches!(
        call(&mut left, replace("a", "too early")),
        ApiEvent::Error { .. }
    ));
    record("a", &a, false);
    assert!(matches!(
        call(&mut left, status("a")),
        ApiEvent::SessionGit { .. }
    ));
    assert!(matches!(
        call(&mut right, status("b")),
        ApiEvent::SessionGit { .. }
    ));
    assert!(matches!(
        call(&mut left, replace("b", "wrong")),
        ApiEvent::Error { .. }
    ));
    assert!(matches!(
        call(&mut right, stage("a")),
        ApiEvent::Error { .. }
    ));
    left.pending_attach_id = Some((1, 2, None));
    assert!(matches!(
        call(&mut left, replace("a", "wrong")),
        ApiEvent::Error { .. }
    ));
    left.pending_attach_id = None;
    left.pending_simple
        .push((1, 3, super::super::super::SimpleKind::Detach));
    assert!(matches!(
        call(&mut left, stage("a")),
        ApiEvent::Error { .. }
    ));
    left.pending_simple.clear();
    let b_index = fs::read(b.join(".git/index")).unwrap();
    assert!(matches!(
        call(&mut left, replace("a", "left")),
        ApiEvent::Ok
    ));
    assert!(matches!(
        call(&mut left, stage("a")),
        ApiEvent::SessionGit { .. }
    ));
    assert_eq!(fs::read_to_string(b.join("main.rs")).unwrap(), "before");
    let large = json!({"id":"b","working_dir":b,"messages":[{"text":"x".repeat(4 * 1024 * 1024)}]});
    fs::write(temp.join("home/sessions/b.json"), large.to_string()).unwrap();
    assert!(matches!(
        call(&mut right, git("b", json!({"kind":"status"}))),
        ApiEvent::SessionGit { .. }
    ));
    // Isolation can change after attachment. It overrides tool choices,
    // including an absent allowlist. Inspection should remain available.
    for tools in [None, Some(json!(["bash", "edit", "write"]))] {
        let mut denied = json!({"id":"b","working_dir":b,"worker_isolation":"read-only"});
        if let Some(tools) = tools {
            denied["tool_allowlist"] = tools;
        }
        fs::write(temp.join("home/sessions/b.json"), denied.to_string()).unwrap();
        assert!(matches!(
            call(&mut right, status("b")),
            ApiEvent::SessionGit { .. }
        ));
        assert!(matches!(
            call(&mut right, replace("b", "wrong")),
            ApiEvent::Error { .. }
        ));
        assert!(matches!(
            call(&mut right, stage("b")),
            ApiEvent::Error { .. }
        ));
        assert_eq!(fs::read(b.join(".git/index")).unwrap(), b_index);
        assert_eq!(fs::read_to_string(b.join("main.rs")).unwrap(), "before");
    }
    record("b", &b, true);
    assert!(matches!(
        call(&mut right, replace("b", "wrong")),
        ApiEvent::Error { .. }
    ));
    assert!(matches!(
        call(&mut right, stage("b")),
        ApiEvent::Error { .. }
    ));
    record("b", &a, false);
    assert!(matches!(
        call(&mut right, status("b")),
        ApiEvent::Error { .. }
    ));
    assert!(matches!(
        call(&mut right, replace("b", "wrong")),
        ApiEvent::Error { .. }
    ));
    record("b", &b, false);
    assert_eq!(fs::read(b.join(".git/index")).unwrap(), b_index);
    assert!(matches!(
        call(&mut right, replace("b", "right")),
        ApiEvent::Ok
    ));
    assert_eq!(fs::read_to_string(a.join("main.rs")).unwrap(), "left");
    assert_eq!(fs::read_to_string(b.join("main.rs")).unwrap(), "right");
    left.session_dirs
        .insert("b".into(), b.display().to_string());
    left.confirm_session("b".into());
    assert!(matches!(
        call(&mut left, status("b")),
        ApiEvent::SessionGit { .. }
    ));
    assert!(matches!(
        call(&mut left, status("a")),
        ApiEvent::Error { .. }
    ));
}

fn project_mcp_requires_an_unrestricted_local_attachment(
    a: &Path,
    b: &Path,
    record: &impl Fn(&str, &Path, bool),
) {
    use crate::project_mcp::{Connection, ProjectMcp, Reply};
    use jcode_harness_api::{
        ClientFrame,
        desktop_control::LOCAL_SESSION_DAEMON_PREFIX,
        project_mcp::{Action, CAPABILITY, Catalog},
    };
    struct Inert;
    impl ProjectMcp for Inert {
        fn apply<'a>(&'a mut self, _: &'a Path, _: Action) -> Reply<'a> {
            Box::pin(async {
                Ok(Catalog {
                    servers: vec![],
                    notice: None,
                    preview: None,
                })
            })
        }
    }
    let mut state = attachment(BridgeMode::LocalSocket, "a", a);
    let list = || {
        serde_json::to_value(ClientFrame::new(
            41,
            ApiRequest::ProjectMcp {
                session_id: "a".into(),
                action: Action::List,
            },
        ))
        .unwrap()
    };
    let factory = || Box::new(Inert) as Box<dyn ProjectMcp>;
    let claim = format!("{LOCAL_SESSION_DAEMON_PREFIX}42:demo");
    for mode in [
        BridgeMode::OwnerDevice,
        BridgeMode::Standard,
        BridgeMode::LiveHandoff,
        BridgeMode::CleanupOnEof,
        BridgeMode::LocalSocket,
    ] {
        let mut caps = if mode == BridgeMode::LocalSocket {
            vec![]
        } else {
            vec![claim.clone()]
        };
        let mut connection = Connection::with_factory(mode, &mut caps, Some(factory));
        assert!(!caps.iter().any(|c| c == CAPABILITY));
        assert!(connection.start(&state, list()).is_err());
    }
    let mut caps = vec![claim];
    let mut connection =
        Connection::with_factory(BridgeMode::LocalSocket, &mut caps, Some(factory));
    assert!(caps.iter().any(|c| c == CAPABILITY));
    record("a", a, true);
    assert!(connection.start(&state, list()).is_err());
    record("a", b, false);
    assert!(connection.start(&state, list()).is_err());
    record("a", a, false);
    state.pending_attach_id = Some((1, 2, None));
    assert!(connection.start(&state, list()).is_err());
    state.pending_attach_id = None;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    connection.start(&state, list()).unwrap();
    assert!(connection.start(&state, list()).is_err());
    state.confirm_session("b".into());
    assert!(matches!(
        runtime.block_on(connection.next(&state)).event,
        ApiEvent::Error {
            code: ErrorCode::PermissionDenied,
            ..
        }
    ));
    state.confirm_session("a".into());
    connection.start(&state, list()).unwrap();
    assert!(
        matches!(runtime.block_on(connection.next(&state)).event,ApiEvent::ProjectMcp{session_id,..} if session_id=="a")
    );
    let original = state.project_mcp_root("a").unwrap();
    let moved = a.with_file_name("saved-a");
    fs::rename(a, &moved).unwrap();
    fs::create_dir(a).unwrap();
    assert!(!(original.authorized)("a"));
    fs::remove_dir(a).unwrap();
    fs::rename(&moved, a).unwrap();
}
