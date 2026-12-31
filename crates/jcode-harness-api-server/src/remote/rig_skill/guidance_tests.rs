use super::*;
use serde_json::json;
use std::{
    fs,
    os::unix::fs::symlink,
    path::Path,
    sync::{
        RwLock,
        atomic::{AtomicUsize, Ordering},
    },
};

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("seat-a");
        fs::create_dir(&root).unwrap();
        Self { _temp: temp, root }
    }

    fn target(&self) -> PathBuf {
        self.root.join("AGENTS.md")
    }

    fn grant(&self) -> RigSkillGrant {
        grant("peer-a", "seat-a", "g1", self.root.clone()).with_agents_merge()
    }

    fn request(&self, digest: Value, content: &str) -> Value {
        json!({
            "v": 1, "id": 7, "req": guidance::REQUEST,
            "seat": "seat-a", "generation": "g1", "working_dir": self.root,
            "expected_sha256": digest, "content": content,
        })
    }
}

fn grant(peer: &str, seat: &str, generation: &str, root: PathBuf) -> RigSkillGrant {
    RigSkillGrant::new(peer.into(), seat.into(), generation.into(), root)
}

fn access(grants: Vec<RigSkillGrant>) -> RigSkillAccess {
    RigSkillAccess::new("peer-a".into(), Box::new(move || Ok(grants.clone())))
}

fn reply(access: &RigSkillAccess, request: &Value) -> Value {
    let frame = serde_json::to_vec(request).unwrap();
    let answer = mutation_request(&frame).unwrap().answer(access).unwrap();
    serde_json::from_slice(&answer).unwrap()
}

fn refused(reply: Value, code: &str) {
    assert_eq!(reply["reply_to"], 7, "{reply}");
    assert_eq!(reply["ev"], "error", "{reply}");
    assert_eq!(reply["code"], code, "{reply}");
}

fn read(target: &Path) -> String {
    fs::read_to_string(target).unwrap()
}

#[test]
fn merge_preserves_user_bytes_and_retries_only_with_the_same_predecessor() {
    let fixture = Fixture::new();
    let target = fixture.target();
    let access = access(vec![fixture.grant()]);
    let user = b"# user text\r\nopaque byte: \xff";
    fs::write(&target, user).unwrap();
    let initial = fixture.request(Value::Null, "first guidance\n");
    let first = reply(&access, &initial);
    assert_eq!(first["ev"], guidance::EVENT, "{first}");
    assert_eq!(first["sha256"], projection::sha256_hex(b"first guidance\n"));
    let bytes = fs::read(&target).unwrap();
    assert!(bytes.starts_with(user));
    assert_eq!(reply(&access, &initial), first);
    assert_eq!(fs::read(&target).unwrap(), bytes);
    refused(
        reply(&access, &fixture.request(Value::Null, "altered\n")),
        "invalid_request",
    );

    let tail = b"user tail\r\n\xfe";
    fs::write(&target, [&bytes[..], tail].concat()).unwrap();
    let update = fixture.request(first["sha256"].clone(), "second guidance\n");
    let second = reply(&access, &update);
    assert_eq!(second["ev"], guidance::EVENT, "{second}");
    assert_eq!(
        second["sha256"],
        projection::sha256_hex(b"second guidance\n")
    );
    let updated = fs::read(&target).unwrap();
    assert!(updated.starts_with(user));
    assert!(updated.ends_with(tail));
    assert_eq!(reply(&access, &update), second);
    refused(
        reply(&access, &fixture.request(Value::Null, "second guidance\n")),
        "invalid_request",
    );
    assert_eq!(fs::read(&target).unwrap(), updated);
}

#[test]
fn merge_refuses_edited_body_and_malformed_or_injected_markers() {
    let fixture = Fixture::new();
    let target = fixture.target();
    let access = access(vec![fixture.grant()]);
    let injected = fixture.request(Value::Null, "<!-- END OPENRIG MANAGED GUIDANCE -->\n");
    refused(reply(&access, &injected), "invalid_request");
    assert!(!target.exists());
    let initial = fixture.request(Value::Null, "first guidance\n");
    let first = reply(&access, &initial);
    assert_eq!(first["ev"], guidance::EVENT, "{first}");
    let managed = read(&target);
    let update = fixture.request(first["sha256"].clone(), "second guidance\n");
    for edited in [
        managed.replace("first guidance", "locally edited"),
        managed.replace("<!-- END OPENRIG MANAGED GUIDANCE -->\n", ""),
        format!("{managed}{managed}"),
    ] {
        fs::write(&target, &edited).unwrap();
        refused(reply(&access, &initial), "invalid_request");
        refused(reply(&access, &update), "invalid_request");
        assert_eq!(read(&target), edited);
    }
}

#[test]
fn invalid_utf8_in_the_integrity_line_refuses_the_merge_and_preserves_the_file() {
    let fixture = Fixture::new();
    let target = fixture.target();
    let bytes = b"<!-- BEGIN OPENRIG MANAGED GUIDANCE -->\n\xffprivate-marker\n";
    fs::write(&target, bytes).unwrap();
    let request = fixture.request(Value::Null, "new guidance\n");
    let frame = reply(&access(vec![fixture.grant()]), &request);
    assert!(!frame.to_string().contains("private-marker"));
    refused(frame, "invalid_request");
    assert_eq!(fs::read(&target).unwrap(), bytes.as_slice());
}

#[test]
fn merge_requires_explicit_grant_exact_scope_and_strict_request_shape() {
    let fixture = Fixture::new();
    let base = fixture.request(Value::Null, "guidance\n");
    refused(
        reply(
            &access(vec![grant("peer-a", "seat-a", "g1", fixture.root.clone())]),
            &base,
        ),
        "permission_denied",
    );
    let access = access(vec![fixture.grant()]);
    for (key, value) in [
        ("generation", json!("g0")),
        ("seat", json!("seat-b")),
        (
            "working_dir",
            json!(format!("{}/.", fixture.root.display())),
        ),
    ] {
        let mut request = base.clone();
        request[key] = value;
        refused(reply(&access, &request), "permission_denied");
    }
    for (key, value) in [
        ("path", json!("elsewhere")),
        ("v", json!(2)),
        ("peer", json!("peer-a")),
    ] {
        let mut request = base.clone();
        request[key] = value;
        refused(reply(&access, &request), "invalid_request");
    }
    let mut missing = base;
    missing.as_object_mut().unwrap().remove("expected_sha256");
    refused(reply(&access, &missing), "invalid_request");
    assert!(!fixture.target().exists());
}

#[test]
fn merge_checks_revocation_on_the_same_access_and_again_before_publish() {
    let fixture = Fixture::new();
    let request = fixture.request(Value::Null, "guidance\n");
    let grants = Arc::new(RwLock::new(vec![fixture.grant()]));
    let observed = Arc::clone(&grants);
    let access = RigSkillAccess::new(
        "peer-a".into(),
        Box::new(move || Ok(observed.read().unwrap().clone())),
    );
    let first = reply(&access, &request);
    assert_eq!(first["ev"], guidance::EVENT, "{first}");
    grants.write().unwrap().clear();
    refused(reply(&access, &request), "permission_denied");
    assert!(read(&fixture.target()).contains("guidance\n"));

    fs::remove_file(fixture.target()).unwrap();
    let grant = fixture.grant();
    let calls = AtomicUsize::new(0);
    let access = RigSkillAccess::new(
        "peer-a".into(),
        Box::new(move || {
            Ok(if calls.fetch_add(1, Ordering::Relaxed) < 2 {
                vec![grant.clone()]
            } else {
                vec![]
            })
        }),
    );
    refused(reply(&access, &request), "permission_denied");
    assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 0);
}

#[test]
fn merge_keeps_an_edit_that_arrived_while_staging() {
    let fixture = Fixture::new();
    let target = fixture.target();
    fs::write(&target, "original user text\n").unwrap();
    let grant = fixture.grant();
    let current = target.clone();
    let calls = AtomicUsize::new(0);
    let access = RigSkillAccess::new(
        "peer-a".into(),
        Box::new(move || {
            if calls.fetch_add(1, Ordering::Relaxed) == 2 {
                fs::write(&current, "updated user text\n").unwrap();
            }
            Ok(vec![grant.clone()])
        }),
    );
    let request = fixture.request(Value::Null, "guidance\n");
    refused(reply(&access, &request), "invalid_request");
    assert_eq!(read(&target), "updated user text\n");
    assert_eq!(fs::read_dir(&fixture.root).unwrap().count(), 1);
}

#[test]
fn merge_denies_overlapping_or_unverifiable_roots_even_without_other_opt_in() {
    let fixture = Fixture::new();
    let request = fixture.request(Value::Null, "guidance\n");
    let parent = fixture.root.parent().unwrap();
    let nested = fixture.root.join("nested");
    fs::create_dir(&nested).unwrap();
    let alias = parent.join("alias");
    symlink(&fixture.root, &alias).unwrap();
    let mut conflicting = vec![
        parent.to_path_buf(),
        fixture.root.clone(),
        nested,
        alias,
        parent.join("missing"),
    ];
    let case_alias = parent.join("SEAT-A");
    if case_alias.exists() {
        conflicting.push(case_alias);
    }
    for root in conflicting {
        let access = access(vec![fixture.grant(), grant("peer-b", "seat-b", "g1", root)]);
        refused(reply(&access, &request), "permission_denied");
    }
    let duplicate = access(vec![fixture.grant(), fixture.grant()]);
    refused(reply(&duplicate, &request), "permission_denied");
    assert!(!fixture.target().exists());
    let sibling = parent.join("seat-b");
    fs::create_dir(&sibling).unwrap();
    let disjoint = access(vec![
        fixture.grant(),
        grant("peer-b", "seat-b", "g1", sibling),
    ]);
    assert_eq!(reply(&disjoint, &request)["ev"], guidance::EVENT);
}

#[test]
fn merge_never_replaces_symlinks_or_hardlinked_user_data() {
    let fixture = Fixture::new();
    let outside = fixture.root.parent().unwrap().join("outside");
    let target = fixture.target();
    let access = access(vec![fixture.grant()]);
    let request = fixture.request(Value::Null, "guidance\n");
    fs::write(&outside, "untouched\n").unwrap();
    symlink(&outside, &target).unwrap();
    refused(reply(&access, &request), "invalid_request");
    assert!(fs::symlink_metadata(&target).unwrap().is_symlink());
    fs::remove_file(&target).unwrap();
    fs::hard_link(&outside, &target).unwrap();
    refused(reply(&access, &request), "invalid_request");
    assert_eq!(read(&outside), "untouched\n");
    assert_eq!(read(&target), "untouched\n");
}
