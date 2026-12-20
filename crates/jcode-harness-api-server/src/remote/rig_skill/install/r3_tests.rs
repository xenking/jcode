use super::*;
use base64::Engine;
use serde_json::json;
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::Path,
};

const RECEIPTS: &str = ".openrig-projected-receipts.json";

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("seat");
        fs::create_dir(&root).unwrap();
        Self { _tmp: tmp, root }
    }

    fn grant(&self, rig: Option<&str>, generation: &str) -> RigSkillAccess {
        let mut grant = RigSkillGrant::new(
            "owner".into(),
            "seat".into(),
            generation.into(),
            self.root.clone(),
        )
        .with_agents_merge();
        if let Some(rig) = rig {
            grant = grant.with_rig(rig.into());
        }
        RigSkillAccess::new("owner".into(), Box::new(move || Ok(vec![grant.clone()])))
    }

    fn access(&self) -> RigSkillAccess {
        self.grant(Some("rig"), "g1")
    }

    fn skill(&self, name: &str) -> PathBuf {
        self.root.join(".agents/skills").join(name)
    }

    fn install(&self, name: &str, id: Option<&str>, files: &[(&str, &str)]) -> Value {
        let files: Vec<_> = files
            .iter()
            .map(|(path, bytes)| {
                json!({
                    "path": path, "sha256": projection::sha256_hex(bytes.as_bytes()),
                    "content_base64": base64::engine::general_purpose::STANDARD.encode(bytes),
                })
            })
            .collect();
        json!({"v": 1, "id": 1, "req": INSTALL_REQUEST, "rig_id": "rig", "seat": "seat",
            "generation": "g1", "working_dir": self.root, "operation_id": id,
            "skill": {"name": name, "version": 1, "files": files}})
    }

    fn merge(&self, id: &str, expected: Value, content: &str) -> Value {
        json!({"v": 1, "id": 1, "req": guidance::REQUEST, "rig_id": "rig", "seat_id": "seat",
            "seat_generation": "g1", "target_cwd": self.root, "operation_id": id,
            "expected_sha256": expected, "content": content})
    }

    fn prune(&self, id: Option<&str>, active: &[&str]) -> Value {
        json!({"v": 1, "id": 1, "req": PRUNE_REQUEST, "rig_id": "rig", "seat_id": "seat",
            "seat_generation": "g1", "target_cwd": self.root, "operation_id": id, "active_skill_names": active})
    }
}

fn call(access: &RigSkillAccess, frame: &Value) -> Value {
    let frame = serde_json::to_vec(frame).unwrap();
    serde_json::from_slice(&mutation_request(&frame).unwrap().answer(access)).unwrap()
}

fn conflict(reply: &Value, prefix: &str) {
    assert_eq!(reply["ev"], "error", "{reply}");
    assert_eq!(reply["code"], "invalid_request", "{reply}");
    assert!(
        reply["message"].as_str().unwrap().starts_with(prefix),
        "{reply}"
    );
}

fn read(path: impl AsRef<Path>) -> String {
    fs::read_to_string(path).unwrap()
}

#[test]
fn replays_original_results_after_later_mutations_and_new_access() {
    let f = Fixture::new();
    let access = f.access();
    let old = f.install(
        "tool",
        Some("install-1"),
        &[("SKILL.md", "old\n"), ("dir/old", "old")],
    );
    let new = f.install(
        "tool",
        Some("install-2"),
        &[("SKILL.md", "new\n"), ("dir/new", "new")],
    );
    let first = call(&access, &old);
    assert_eq!(first["ev"], INSTALLED_EVENT, "{first}");
    let old_inode = fs::metadata(f.skill("tool")).unwrap().ino();
    let newer = call(&access, &new);
    assert_eq!(newer["ev"], INSTALLED_EVENT, "{newer}");
    assert_ne!(old_inode, fs::metadata(f.skill("tool")).unwrap().ino());
    assert!(!f.skill("tool").join("dir/old").exists());
    assert_eq!(read(f.skill("tool").join("dir/new")), "new");

    let guidance = f.merge("guidance-1", Value::Null, "one\n");
    let merged = call(&access, &guidance);
    let later = f.merge("guidance-2", merged["sha256"].clone(), "two\n");
    assert_eq!(call(&access, &later)["ev"], guidance::EVENT);

    let access = f.access();
    let mut retry = old.clone();
    retry["id"] = 99.into();
    retry["skill"]["files"].as_array_mut().unwrap().reverse();
    let mut expected = first;
    expected["reply_to"] = 99.into();
    let receipt = f.root.join(RECEIPTS);
    let inode = fs::metadata(&receipt).unwrap().ino();
    assert_eq!(call(&access, &retry), expected);
    assert_eq!(call(&access, &guidance), merged);
    assert_eq!(
        fs::metadata(&receipt).unwrap().ino(),
        inode,
        "replay must not rewrite receipts"
    );
    assert_eq!(fs::metadata(&receipt).unwrap().mode() & 0o7777, 0o600);
    assert_eq!(read(f.skill("tool").join("SKILL.md")), "new\n");
    assert!(read(f.root.join("AGENTS.md")).contains("\ntwo\n"));
}

#[test]
fn replay_conflicts_on_changed_input_kind_or_scope_and_reauthorizes() {
    let f = Fixture::new();
    let access = f.access();
    let request = f.install("tool", Some("shared"), &[("SKILL.md", "original\n")]);
    assert_eq!(call(&access, &request)["ev"], INSTALLED_EVENT);
    conflict(
        &call(
            &access,
            &f.install("tool", Some("shared"), &[("SKILL.md", "changed\n")]),
        ),
        "operation_id_conflict:",
    );
    conflict(
        &call(&access, &f.merge("shared", Value::Null, "guidance\n")),
        "operation_id_conflict:",
    );
    let mut request = request;
    request["generation"] = "g2".into();
    assert_eq!(call(&access, &request)["code"], "permission_denied");
    conflict(
        &call(&f.grant(Some("rig"), "g2"), &request),
        "operation_id_conflict:",
    );
    request["generation"] = "g1".into();
    assert_eq!(
        call(&f.grant(None, "g1"), &request)["code"],
        "permission_denied"
    );
    request["rig_id"] = "another".into();
    conflict(
        &call(&f.grant(Some("another"), "g1"), &request),
        "operation_id_conflict:",
    );
    assert_eq!(read(f.skill("tool").join("SKILL.md")), "original\n");
}

#[test]
fn durable_grant_matches_only_its_peer_rig_seat_and_exact_root() {
    let f = Fixture::new();
    let grant =
        RigSkillGrant::new_seat_scoped("owner".into(), "rig".into(), "seat".into(), f.root.clone());
    let merge = f.merge("merge", Value::Null, "guidance\n");
    let skill_only = RigSkillAccess::new(
        "owner".into(),
        Box::new({
            let grant = grant.clone();
            move || Ok(vec![grant.clone()])
        }),
    );
    assert_eq!(call(&skill_only, &merge)["code"], "permission_denied");

    let grant = grant.with_agents_merge();
    let new_access = |peer: &str| {
        let grant = grant.clone();
        RigSkillAccess::new(peer.into(), Box::new(move || Ok(vec![grant.clone()])))
    };
    let sibling = f.root.with_file_name("sibling");
    fs::create_dir(&sibling).unwrap();
    assert_eq!(
        call(&new_access("other-owner"), &merge)["code"],
        "permission_denied"
    );
    let access = new_access("owner");
    for (field, value) in [
        ("rig_id", json!("other-rig")),
        ("rig_id", Value::Null),
        ("seat_id", json!("other-seat")),
        ("target_cwd", json!(sibling)),
        ("target_cwd", json!(format!("{}/.", f.root.display()))),
    ] {
        let mut wrong = merge.clone();
        wrong[field] = value;
        if wrong["rig_id"].is_null() {
            wrong.as_object_mut().unwrap().remove("operation_id");
        }
        assert_eq!(
            call(&access, &wrong)["code"],
            "permission_denied",
            "{wrong}"
        );
    }
    let mut missing_generation = merge.clone();
    missing_generation
        .as_object_mut()
        .unwrap()
        .remove("seat_generation");
    assert_eq!(
        call(&access, &missing_generation)["code"],
        "invalid_request"
    );
    assert!(!f.root.join("AGENTS.md").exists());
    assert!(!sibling.join("AGENTS.md").exists());
    assert_eq!(call(&access, &merge)["ev"], guidance::EVENT);
}

#[test]
fn durable_grants_do_not_override_duplicate_or_overlapping_grants() {
    let f = Fixture::new();
    let grant = |peer: &str, rig: &str, seat: &str, root| {
        RigSkillGrant::new_seat_scoped(peer.into(), rig.into(), seat.into(), root)
            .with_agents_merge()
    };
    let durable = grant("owner", "rig", "seat", f.root.clone());
    let nested = f.root.join("other-seat");
    fs::create_dir(&nested).unwrap();
    let legacy = |generation: &str| {
        RigSkillGrant::new(
            "owner".into(),
            "seat".into(),
            generation.into(),
            f.root.clone(),
        )
        .with_rig("rig".into())
    };
    let request = f.merge("merge", Value::Null, "guidance\n");
    for competing in [
        durable.clone(),
        legacy("g1"),
        legacy("g2"),
        grant("other-owner", "rig", "seat", f.root.clone()),
        grant("owner", "other-rig", "seat", f.root.clone()),
        grant("owner", "rig", "other-seat", nested),
    ] {
        let grants = vec![durable.clone(), competing];
        let access = RigSkillAccess::new("owner".into(), Box::new(move || Ok(grants.clone())));
        assert_eq!(call(&access, &request)["code"], "permission_denied");
    }
    assert!(!f.root.join("AGENTS.md").exists());
}

#[test]
fn prune_preserves_edits_and_unmanaged_skills_and_replays_removals() {
    let f = Fixture::new();
    let access = f.access();
    for name in [
        "clean",
        "extra",
        "edited",
        "link",
        "active",
        "different-scope",
        "missing-file",
    ] {
        let installed = call(
            &access,
            &f.install(
                name,
                None,
                &[("SKILL.md", "original\n"), ("refs/file", "ref")],
            ),
        );
        assert_eq!(installed["ev"], INSTALLED_EVENT, "{installed}");
    }
    let unrelated = f.skill("manual");
    fs::create_dir(&unrelated).unwrap();
    fs::write(unrelated.join("SKILL.md"), "local").unwrap();
    fs::write(f.skill("extra").join("refs/local"), "keep me").unwrap();
    fs::write(f.skill("edited").join("SKILL.md"), "edited").unwrap();
    fs::remove_file(f.skill("missing-file").join("refs/file")).unwrap();
    fs::remove_file(f.skill("link").join("refs/file")).unwrap();
    symlink(
        unrelated.join("SKILL.md"),
        f.skill("link").join("refs/file"),
    )
    .unwrap();
    let renamed = f.skill("different-scope").join(".rig-skill-receipt.json");
    fs::write(&renamed, read(&renamed).replace("\"g1\"", "\"g2\"")).unwrap();

    for name in ["extra", "edited", "link", "manual", "missing-file"] {
        let install = f.install(name, Some("failed-install"), &[("SKILL.md", "new\n")]);
        conflict(&call(&access, &install), "skill_modified_conflict:");
    }
    let ledger: Value = serde_json::from_str(&read(f.root.join(RECEIPTS))).unwrap();
    assert_eq!(
        ledger["completed"],
        json!({}),
        "failure must not complete an operation"
    );

    let prune = f.prune(Some("prune-1"), &["absent", "active"]);
    let result = call(&access, &prune);
    assert_eq!(result["ev"], PRUNED_EVENT, "{result}");
    assert_eq!(result["removed"], json!(["clean"]));
    assert_eq!(
        result["skipped_modified"],
        json!(["different-scope", "edited", "extra", "link", "missing-file"])
    );
    assert_eq!(result["unchanged"], json!(["active"]));
    assert!(!f.skill("clean").exists());
    assert_eq!(read(f.skill("extra").join("refs/local")), "keep me");
    assert_eq!(read(unrelated.join("SKILL.md")), "local");
    assert_eq!(read(f.skill("edited").join("SKILL.md")), "edited");
    assert!(f.skill("different-scope").exists());

    let reinstalled = call(
        &access,
        &f.install("clean", Some("new-install"), &[("SKILL.md", "new\n")]),
    );
    assert_eq!(reinstalled["ev"], INSTALLED_EVENT, "{reinstalled}");
    assert_eq!(
        call(
            &f.access(),
            &f.prune(Some("prune-1"), &["active", "absent"])
        ),
        result
    );
    assert_eq!(read(f.skill("clean").join("SKILL.md")), "new\n");
    conflict(
        &call(&access, &f.prune(Some("prune-1"), &[])),
        "operation_id_conflict:",
    );
}

#[test]
fn central_manifests_follow_the_seat_across_generations_and_reject_a_local_forgery() {
    let f = Fixture::new();
    let g1 = f.access();
    for name in ["prune-after-rotation", "update-after-rotation"] {
        assert_eq!(
            call(&g1, &f.install(name, None, &[("SKILL.md", "old\n")]))["ev"],
            INSTALLED_EVENT
        );
    }
    let ledger: Value = serde_json::from_str(&read(f.root.join(RECEIPTS))).unwrap();
    assert_eq!(
        ledger["managed"]["rig"]["seat"]["prune-after-rotation"]["generation"],
        "g1"
    );

    let clean = f.skill("prune-after-rotation");
    let forged = f.skill("forged");
    fs::create_dir(&forged).unwrap();
    fs::copy(clean.join("SKILL.md"), forged.join("SKILL.md")).unwrap();
    let lookalike =
        read(clean.join(".rig-skill-receipt.json")).replace("prune-after-rotation", "forged");
    fs::write(forged.join(".rig-skill-receipt.json"), lookalike).unwrap();

    let g2 = f.grant(Some("rig"), "g2");
    let mut update = f.install(
        "update-after-rotation",
        Some("new-gen"),
        &[("SKILL.md", "updated\n")],
    );
    update["generation"] = "g2".into();
    assert_eq!(call(&g1, &update)["code"], "permission_denied");
    assert_eq!(call(&g2, &update)["ev"], INSTALLED_EVENT);
    assert_eq!(
        read(f.skill("update-after-rotation").join("SKILL.md")),
        "updated\n"
    );

    let mut prune = f.prune(None, &["update-after-rotation"]);
    prune["seat_generation"] = "g2".into();
    let foreign = f.grant(Some("other-rig"), "g2");
    let mut foreign_prune = prune.clone();
    foreign_prune["rig_id"] = "other-rig".into();
    assert_eq!(call(&foreign, &foreign_prune)["removed"], json!([]));
    assert!(clean.exists());
    let pruned = call(&g2, &prune);
    assert_eq!(
        pruned["removed"],
        json!(["prune-after-rotation"]),
        "{pruned}"
    );
    assert!(!clean.exists());
    assert!(forged.exists());
    let mut forged_install = f.install("forged", None, &[("SKILL.md", "updated\n")]);
    forged_install["generation"] = "g2".into();
    conflict(&call(&g2, &forged_install), "skill_modified_conflict:");
}

#[test]
fn rejects_unsafe_receipts_and_never_touches_the_link_target() {
    let f = Fixture::new();
    let access = f.access();
    let receipt = f.root.join(RECEIPTS);
    let outside = f.root.with_file_name("external-receipts");
    fs::write(&outside, "{}").unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
    symlink(&outside, &receipt).unwrap();
    let install = f.install("tool", Some("install"), &[("SKILL.md", "content\n")]);
    assert_eq!(call(&access, &install)["ev"], "error");
    assert_eq!(read(&outside), "{}");
    assert!(!f.skill("tool").exists());
    fs::remove_file(&receipt).unwrap();
    fs::hard_link(&outside, &receipt).unwrap();
    assert_eq!(call(&access, &install)["code"], "permission_denied");
    fs::remove_file(&receipt).unwrap();
    fs::write(&receipt, "{}").unwrap();
    fs::set_permissions(&receipt, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(call(&access, &install)["code"], "permission_denied");
    fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&receipt, "bad JSON").unwrap();
    assert_eq!(call(&access, &install)["ev"], "error");
    assert!(!f.skill("tool").exists());
    assert_eq!(read(&receipt), "bad JSON");
}

#[test]
fn scoped_install_does_not_shadow_legacy_and_prune_preserves_it() {
    let f = Fixture::new();
    let mut legacy = f.install("tool", None, &[("SKILL.md", "legacy\n")]);
    legacy.as_object_mut().unwrap().remove("rig_id");
    assert_eq!(call(&f.grant(None, "g1"), &legacy)["ev"], INSTALLED_EVENT);
    let projected = f.install("tool", Some("projection"), &[("SKILL.md", "projection\n")]);
    conflict(&call(&f.access(), &projected), "skill_modified_conflict:");
    assert_eq!(call(&f.access(), &legacy)["code"], "permission_denied");
    let prune = call(&f.access(), &f.prune(None, &[]));
    assert_eq!(prune["removed"], json!([]));
    assert_eq!(read(f.root.join(".jcode/skills/tool/SKILL.md")), "legacy\n");
    assert!(!f.skill("tool").exists());
}
