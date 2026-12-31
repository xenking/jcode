use super::*;
use base64::Engine;
use serde_json::json;
use std::path::Path;

const PEER: &str = "peer-a";
const SEAT: &str = "seat-1";
const GENERATION: &str = "g1";

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap().join("seat");
        std::fs::create_dir(&root).unwrap();
        Self { _temp: temp, root }
    }

    fn access(&self, peer: &str) -> RigSkillAccess {
        self.access_with(peer, Vec::new())
    }

    fn access_with(&self, peer: &str, extra: Vec<RigSkillGrant>) -> RigSkillAccess {
        let mut grants = vec![RigSkillGrant::new(
            PEER.into(),
            SEAT.into(),
            GENERATION.into(),
            self.root.clone(),
        )];
        grants.extend(extra);
        RigSkillAccess::new(peer.into(), Box::new(move || Ok(grants.clone())))
    }

    fn skill_dir(&self, name: &str) -> PathBuf {
        self.root.join(".jcode/skills").join(name)
    }
}

fn file(path: &str, content: &str) -> Value {
    json!({
        "path": path,
        "sha256": projection::sha256_hex(content.as_bytes()),
        "content_base64": base64::engine::general_purpose::STANDARD.encode(content),
    })
}

fn request(root: &Path, name: &str, files: Vec<Value>) -> Value {
    json!({
        "v": 1, "id": 7, "req": INSTALL_REQUEST,
        "seat": SEAT, "generation": GENERATION, "working_dir": root,
        "skill": {"name": name, "version": 1, "required": true, "files": files},
    })
}

fn marker_files() -> Vec<Value> {
    vec![
        file("refs/marker.txt", "nested marker 42\n"),
        file("SKILL.md", "---\nname: probe\n---\nmarker 42\n"),
    ]
}

fn reply(access: &RigSkillAccess, frame: Value) -> Value {
    serde_json::from_slice(&answer(access, frame).unwrap()).unwrap()
}

fn assert_refused(reply: &Value, code: &str) {
    assert_eq!(reply["ev"], "error", "{reply}");
    assert_eq!(reply["code"], code, "{reply}");
    assert_eq!(reply["reply_to"], 7, "{reply}");
}

fn stage_dirs_left(fixture: &Fixture) -> bool {
    std::fs::read_dir(fixture.root.join(".jcode")).is_ok_and(|dir| {
        dir.filter_map(|entry| entry.ok()).any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".rig-skill-stage-")
        })
    })
}

/// No skill and no staging directory below the root.
fn untouched(fixture: &Fixture) -> bool {
    !stage_dirs_left(fixture) && !fixture.skill_dir("probe").exists()
}

#[test]
fn invalid_receipts_produce_an_error_reply_without_echoing_values() {
    for receipt in [
        Value::Null,
        json!("private-marker"),
        json!(["private-marker"]),
    ] {
        let line = reply_line(7, INSTALLED_EVENT, Ok(receipt)).unwrap();
        assert_eq!(line.last(), Some(&b'\n'));
        let frame: Value = serde_json::from_slice(&line).unwrap();
        assert_refused(&frame, "internal");
        assert!(!frame.to_string().contains("private-marker"));
    }
}

#[test]
fn installs_files_with_a_receipt_and_answers_a_repeat_identically() {
    let fixture = Fixture::new();
    let access = fixture.access(PEER);
    let first = answer(&access, request(&fixture.root, "probe", marker_files())).unwrap();
    let installed: Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(installed["ev"], INSTALLED_EVENT, "{installed}");
    assert_eq!(installed["reply_to"], 7);
    assert_eq!(installed["seat"], SEAT);
    assert_eq!(installed["generation"], GENERATION);
    assert_eq!(installed["name"], "probe");
    let paths: Vec<&str> = installed["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["SKILL.md", "refs/marker.txt"]);
    let dir = fixture.skill_dir("probe");
    assert_eq!(
        std::fs::read_to_string(dir.join("refs/marker.txt")).unwrap(),
        "nested marker 42\n"
    );
    let receipt = std::fs::read(dir.join(".rig-skill-receipt.json")).unwrap();

    let second = answer(&access, request(&fixture.root, "probe", marker_files())).unwrap();
    assert_eq!(second, first, "a repeat must give the same receipt");
    assert_eq!(
        std::fs::read(dir.join(".rig-skill-receipt.json")).unwrap(),
        receipt
    );
    assert!(!stage_dirs_left(&fixture));
}

#[test]
fn failed_cleanup_keeps_the_original_refusal_and_unmanaged_files() {
    let fixture = Fixture::new();
    let root = root::Root::open(&fixture.root).unwrap();
    root.lock().unwrap();
    let install = projection::parse(request(&fixture.root, "probe", marker_files())).unwrap();
    let mut extra = PathBuf::new();
    let result = install::install(&root, &install, None, || {
        let stage = std::fs::read_dir(fixture.root.join(".jcode"))
            .unwrap()
            .map(|entry| entry.unwrap())
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".rig-skill-stage-")
            })
            .unwrap()
            .path();
        extra = stage.join("refs/unmanaged");
        std::fs::write(&extra, b"preserve").unwrap();
        Err(Refusal::Denied("grant changed".into()))
    });
    assert_eq!(result, Err(Refusal::Denied("grant changed".into())));
    assert_eq!(std::fs::read(&extra).unwrap(), b"preserve".as_slice());
    assert!(!extra.with_file_name("marker.txt").exists());
    assert!(!fixture.skill_dir("probe").exists());
}

#[test]
fn a_failed_publish_leaves_no_skill_and_no_stage() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let skills = fixture.root.join(".jcode/skills");
    std::fs::create_dir_all(&skills).unwrap();
    std::fs::set_permissions(&skills, std::fs::Permissions::from_mode(0o555)).unwrap();
    let refused = reply(
        &fixture.access(PEER),
        request(&fixture.root, "probe", marker_files()),
    );
    std::fs::set_permissions(&skills, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_refused(&refused, "internal");
    assert!(untouched(&fixture));
}

#[test]
fn only_the_exact_grant_for_the_transport_peer_installs() {
    let fixture = Fixture::new();
    let stranger = reply(
        &fixture.access("peer-b"),
        request(&fixture.root, "probe", marker_files()),
    );
    assert_refused(&stranger, "permission_denied");
    let access = fixture.access(PEER);
    for (field, value) in [
        ("seat", json!("seat-2")),
        ("generation", json!("g2")),
        ("working_dir", json!(fixture.root.join("sub"))),
    ] {
        let mut frame = request(&fixture.root, "probe", marker_files());
        frame[field] = value;
        assert_refused(&reply(&access, frame), "permission_denied");
    }
    let unreadable = RigSkillAccess::new(PEER.into(), Box::new(|| anyhow::bail!("bad file")));
    assert_refused(
        &reply(&unreadable, request(&fixture.root, "probe", marker_files())),
        "permission_denied",
    );
    assert!(!fixture.root.join(".jcode").exists());
}

#[test]
fn a_root_shared_with_another_seat_is_refused() {
    let fixture = Fixture::new();
    let parent = fixture.root.parent().unwrap().to_path_buf();
    let access = fixture.access_with(
        PEER,
        vec![RigSkillGrant::new(
            PEER.into(),
            "seat-2".into(),
            GENERATION.into(),
            parent,
        )],
    );
    assert_refused(
        &reply(&access, request(&fixture.root, "probe", marker_files())),
        "permission_denied",
    );
    assert!(!fixture.root.join(".jcode").exists());
}

#[test]
fn links_in_the_root_or_the_skill_path_are_refused_and_left_alone() {
    let fixture = Fixture::new();
    let outside = fixture.root.parent().unwrap().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::create_dir(fixture.root.join(".jcode")).unwrap();
    std::os::unix::fs::symlink(&outside, fixture.root.join(".jcode/skills")).unwrap();
    let access = fixture.access(PEER);
    assert_refused(
        &reply(&access, request(&fixture.root, "probe", marker_files())),
        "permission_denied",
    );
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);

    // A root reached through a link is not the granted canonical root.
    let alias = fixture.root.parent().unwrap().join("alias");
    std::os::unix::fs::symlink(&fixture.root, &alias).unwrap();
    let linked = fixture.access_with(
        PEER,
        vec![RigSkillGrant::new(
            PEER.into(),
            SEAT.into(),
            GENERATION.into(),
            alias.clone(),
        )],
    );
    assert_refused(
        &reply(&linked, request(&alias, "probe", marker_files())),
        "permission_denied",
    );

    // A link where the skill would go is a conflict, not a target.
    std::fs::remove_file(fixture.root.join(".jcode/skills")).unwrap();
    std::fs::create_dir(fixture.root.join(".jcode/skills")).unwrap();
    std::os::unix::fs::symlink(&outside, fixture.skill_dir("probe")).unwrap();
    let conflict = reply(&access, request(&fixture.root, "probe", marker_files()));
    assert_refused(&conflict, "invalid_request");
    assert!(
        conflict["message"]
            .as_str()
            .unwrap()
            .starts_with("conflict:")
    );
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn a_fifo_in_place_of_the_receipt_is_a_conflict_not_a_hang() {
    let fixture = Fixture::new();
    let dir = fixture.skill_dir("probe");
    std::fs::create_dir_all(&dir).unwrap();
    let fifo = dir.join(".rig-skill-receipt.json");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(made.success());
    let conflict = reply(
        &fixture.access(PEER),
        request(&fixture.root, "probe", marker_files()),
    );
    assert_refused(&conflict, "invalid_request");
}

#[test]
fn existing_user_data_and_other_content_are_never_overwritten() {
    let fixture = Fixture::new();
    let access = fixture.access(PEER);
    let user = fixture.skill_dir("mine");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(user.join("SKILL.md"), "user skill\n").unwrap();
    let refused = reply(&access, request(&fixture.root, "mine", marker_files()));
    assert_refused(&refused, "invalid_request");
    assert_eq!(
        std::fs::read_to_string(user.join("SKILL.md")).unwrap(),
        "user skill\n"
    );

    let installed = reply(&access, request(&fixture.root, "probe", marker_files()));
    assert_eq!(installed["ev"], INSTALLED_EVENT);
    let changed = vec![file("SKILL.md", "---\nname: probe\n---\nmarker 43\n")];
    assert_refused(
        &reply(&access, request(&fixture.root, "probe", changed)),
        "invalid_request",
    );
    let skill = fixture.skill_dir("probe").join("SKILL.md");
    std::fs::write(&skill, "edited\n").unwrap();
    assert_refused(
        &reply(&access, request(&fixture.root, "probe", marker_files())),
        "invalid_request",
    );
    assert_eq!(std::fs::read_to_string(&skill).unwrap(), "edited\n");
}

#[test]
fn invalid_names_are_refused_without_substitution_or_disclosure() {
    let fixture = Fixture::new();
    let access = fixture.access(PEER);
    for invalid in ["private-marker\0tail", "private-marker/../tail"] {
        assert_eq!(
            root::stage_name(invalid).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        for frame in [
            request(&fixture.root, invalid, marker_files()),
            request(
                &fixture.root,
                "probe",
                vec![file("SKILL.md", "x"), file(invalid, "y")],
            ),
        ] {
            let refused = reply(&access, frame);
            assert_refused(&refused, "invalid_request");
            assert!(!refused.to_string().contains("private-marker"));
        }
    }
    assert_eq!(std::fs::read_dir(&fixture.root).unwrap().count(), 0);
}

#[test]
fn bad_legacy_manifests_are_conflicts_and_remain_untouched() {
    let fixture = Fixture::new();
    let access = fixture.access(PEER);
    let install = request(&fixture.root, "probe", marker_files());
    assert_eq!(reply(&access, install.clone())["ev"], INSTALLED_EVENT);
    let path = fixture.skill_dir("probe").join(".rig-skill-receipt.json");
    let mut invalid_scope: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let mut invalid_path = invalid_scope.clone();
    invalid_scope["generation"] = json!("private-marker\0");
    invalid_path["files"][0]["path"] = json!("private-marker\0");
    for bytes in [
        b"private-marker".to_vec(),
        serde_json::to_vec(&invalid_scope).unwrap(),
        serde_json::to_vec(&invalid_path).unwrap(),
    ] {
        std::fs::write(&path, &bytes).unwrap();
        let refused = reply(&access, install.clone());
        assert_refused(&refused, "invalid_request");
        assert!(
            refused["message"]
                .as_str()
                .unwrap()
                .starts_with("conflict:")
        );
        assert!(!refused.to_string().contains("private-marker"));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(!stage_dirs_left(&fixture));
    }
}

#[test]
fn a_bad_file_anywhere_in_the_request_writes_nothing() {
    let fixture = Fixture::new();
    let access = fixture.access(PEER);
    let mut bad_digest = marker_files();
    bad_digest[0]["sha256"] = json!(projection::sha256_hex(b"other"));
    let traversal = vec![file("SKILL.md", "x"), file("../escape", "x")];
    let hidden = vec![file("SKILL.md", "x"), file(".hidden/a", "x")];
    let empty_component = vec![file("SKILL.md", "x"), file("a//b", "x")];
    let absolute = vec![file("SKILL.md", "x"), file("/etc/x", "x")];
    let case_clash = vec![file("SKILL.md", "x"), file("skill.md", "x")];
    let file_and_dir = vec![file("SKILL.md", "x"), file("a", "x"), file("A/b", "x")];
    let no_manifest = vec![file("refs/SKILL.md", "x")];
    let too_many = (0..65).map(|i| file(&format!("f{i}"), "x")).collect();
    let too_big = vec![file("SKILL.md", &"x".repeat(1024 * 1024 + 1))];
    for files in [
        bad_digest,
        traversal,
        hidden,
        empty_component,
        absolute,
        case_clash,
        file_and_dir,
        no_manifest,
        too_many,
        too_big,
    ] {
        let refused = reply(&access, request(&fixture.root, "probe", files));
        assert_refused(&refused, "invalid_request");
        assert!(untouched(&fixture));
    }
    for name in [".probe", "../probe", "pro/be", ""] {
        assert_refused(
            &reply(&access, request(&fixture.root, name, marker_files())),
            "invalid_request",
        );
    }
    assert!(!fixture.root.join(".jcode").exists());
}

#[tokio::test]
async fn the_gate_answers_installs_itself_and_advertises_the_capability() {
    let fixture = Fixture::new();
    let (peer_end, gate_peer) = tokio::io::duplex(1 << 20);
    let (gate_bridge, bridge_end) = tokio::io::duplex(1 << 20);
    let (peer_read, gate_out) = tokio::io::split(gate_peer);
    let hello = b"{\"v\":1,\"id\":1,\"req\":\"hello\"}\n".to_vec();
    let gate = tokio::spawn(relay(
        hello,
        BufReader::new(peer_read),
        gate_out,
        gate_bridge,
        Arc::new(fixture.access(PEER)),
    ));
    let bridge = tokio::spawn(async move {
        use tokio::io::AsyncBufReadExt;
        let (read, mut write) = tokio::io::split(bridge_end);
        let mut read = BufReader::new(read);
        let mut seen = Vec::new();
        let mut line = String::new();
        while read.read_line(&mut line).await.unwrap() > 0 {
            let frame: Value = serde_json::from_str(&line).unwrap();
            line.clear();
            let reply = if frame["req"] == "hello" {
                json!({"v":1,"reply_to":1,"ev":"hello_ok","version":1,"server":"t","capabilities":["x"]})
            } else {
                json!({"v":1,"reply_to":frame["id"],"ev":"pong"})
            };
            seen.push(frame["req"].as_str().unwrap().to_owned());
            write
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
        seen
    });
    let (peer_read, mut peer_write) = tokio::io::split(peer_end);
    let mut peer_read = BufReader::new(peer_read);
    let mut next = async || {
        use tokio::io::AsyncBufReadExt;
        let mut line = String::new();
        peer_read.read_line(&mut line).await.unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };
    let hello_ok = next().await;
    assert_eq!(
        hello_ok["capabilities"],
        json!(["x", RIG_SKILL_INSTALL_CAPABILITY])
    );
    let install = request(&fixture.root, "probe", marker_files());
    peer_write
        .write_all(format!("{install}\n{}\n", json!({"v":1,"id":8,"req":"ping"})).as_bytes())
        .await
        .unwrap();
    let mut replies = [next().await, next().await];
    replies.sort_by_key(|reply| reply["reply_to"].as_u64());
    assert_eq!(replies[0]["ev"], INSTALLED_EVENT);
    assert_eq!(replies[1]["ev"], "pong");
    peer_write.shutdown().await.unwrap();
    assert_eq!(bridge.await.unwrap(), ["hello", "ping"]);
    gate.await.unwrap().unwrap();
}
