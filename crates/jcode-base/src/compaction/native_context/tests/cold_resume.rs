use super::*;

const COLD_DOMAIN: [u8; 32] = [9; 32];

fn cold_fixture(
    id: &str,
    artifact: bool,
) -> (Session, CompactionManager, Option<std::path::PathBuf>) {
    cold_fixture_with_lines(id, artifact, 0)
}

fn cold_fixture_with_lines(
    id: &str,
    artifact: bool,
    padding: usize,
) -> (Session, CompactionManager, Option<std::path::PathBuf>) {
    let mut session = Session::create_with_id(format!("session_native_context_{id}"), None, None);
    session.add_message(
        Role::User,
        Message::user("Keep src/current.rs and preserve the active decision.").content,
    );
    use sha2::Digest as _;
    let old = format!(
        "orchidcluster validation key PINK-42{}\n{}",
        "z".repeat(padding),
        "different old sample state for the orchid cluster\n".repeat(150)
    );
    let artifact_path = if artifact {
        let digest = hex::encode(sha2::Sha256::digest(old.as_bytes()));
        let directory = crate::session::tool_result_dir(session.id()).unwrap();
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(&digest);
        std::fs::write(&path, &old).unwrap();
        pair(
            &mut session,
            "pink",
            "bash",
            &format!(
                "Result stored ({} bytes): result:{digest}. Use read_result.\n{}",
                old.len(),
                "old result preview\n".repeat(160)
            ),
            false,
        );
        Some(path)
    } else {
        pair(&mut session, "pink", "bash", &old, false);
        None
    };
    pair(
        &mut session,
        "green",
        "bash",
        &format!(
            "forestcache validation key GREEN-15{}\n{}",
            "g".repeat(padding),
            "separate old sample state for the forest cache\n".repeat(150)
        ),
        false,
    );
    pair(
        &mut session,
        "keep1",
        "read",
        "Protect the current checklist.",
        false,
    );
    pair(
        &mut session,
        "keep2",
        "grep",
        "Protect current diagnostic coordinates.",
        false,
    );
    let mut manager = CompactionManager::new();
    let offer = manager.native_context_offers(&session).remove(0);
    let receipt = proposal(&manager, &session, &offer);
    carrier(&mut session, "approved", &offer);
    result(&mut session, "approved", &receipt.text(), false);
    manager
        .refresh_native_context(&mut session, true, true, |_| true)
        .unwrap();
    (session, manager, artifact_path)
}

fn cold_goal(
    manager: &CompactionManager,
    session: &mut Session,
    question: &str,
) -> ColdResumeDraft {
    let index = session.message_count();
    let id = session.add_message(Role::User, Message::user(question).content);
    manager
        .prepare_cold_resume(session, index, &id, COLD_DOMAIN, 20_000)
        .unwrap()
}

fn wire_receipt(manager: &CompactionManager, session: &Session) -> String {
    let inspection = inspection(manager, session);
    inspection
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } if tool_use_id == "approved" => Some(content.clone()),
            _ => None,
        })
        .unwrap()
}

#[test]
fn cold_resume_different_goals_keep_fold_and_restore_warm_representation_on_disk() {
    let _home = TestHome::new();
    let (seed, _, _) = cold_fixture("cold_clones", false);
    let canonical_before = seed.messages_for_provider_uncached();
    let snapshot_file = crate::session::session_path(seed.id()).unwrap();
    let journal_file = crate::session::session_journal_path(seed.id()).unwrap();
    let snapshot = std::fs::read(&snapshot_file).unwrap();
    let journal = std::fs::read(&journal_file).ok();
    let cold = |question: &str, fact: &str, excluded: &str| {
        std::fs::write(&snapshot_file, &snapshot).unwrap();
        if let Some(journal) = &journal {
            std::fs::write(&journal_file, journal).unwrap();
        } else if journal_file.exists() {
            std::fs::remove_file(&journal_file).unwrap();
        }
        let mut session = Session::load(seed.id()).unwrap();
        let mut manager = CompactionManager::new();
        manager
            .refresh_native_context(&mut session, true, false, |_| true)
            .unwrap();
        let stock = wire_receipt(&manager, &session);
        let draft = cold_goal(&manager, &mut session, question);
        let selected = draft
            .candidates
            .iter()
            .position(|item| item.text.contains(fact))
            .unwrap();
        let projected = manager
            .apply_cold_resume(
                &mut session,
                draft,
                COLD_DOMAIN,
                20_000,
                &[selected],
                || true,
            )
            .unwrap();
        assert_eq!(projected.len(), 1);
        let wire = wire_receipt(&manager, &session);
        assert!(wire.starts_with(&stock));
        assert!(
            wire.contains(fact) && !wire.contains(excluded) && wire.contains("context restore")
        );
        let request = inspection(&manager, &session);
        let calls = tool_ids(&request.messages);
        assert!(!calls.contains(&"pink") && !calls.contains(&"green"));
        assert!(
            calls.contains(&"keep1") && calls.contains(&"keep2") && calls.contains(&"approved")
        );
        assert!(manager.native_context_projected_tokens(&request) < 20_000);
        let canonical = session.messages_for_provider_uncached();
        assert_eq!(
            serde_json::to_value(&canonical[..canonical_before.len()]).unwrap(),
            serde_json::to_value(&canonical_before).unwrap(),
        );
        let sid = session.id().to_owned();
        drop(session);
        let mut resumed = Session::load(&sid).unwrap();
        let mut resumed_manager = CompactionManager::new();
        resumed_manager
            .refresh_native_context(&mut resumed, true, false, |_| true)
            .unwrap();
        resumed_manager.refresh_cold_resume(&mut resumed, Some(COLD_DOMAIN));
        assert_eq!(wire_receipt(&resumed_manager, &resumed), wire);
        resumed_manager.refresh_cold_resume(&mut resumed, Some([0; 32]));
        assert_eq!(wire_receipt(&resumed_manager, &resumed), stock);
        resumed_manager.refresh_cold_resume(&mut resumed, Some(COLD_DOMAIN));
        assert_eq!(wire_receipt(&resumed_manager, &resumed), stock);
        wire
    };
    let a = cold("What is the orchidcluster key?", "PINK-42", "GREEN-15");
    let b = cold("What is the forestcache key?", "GREEN-15", "PINK-42");
    assert_ne!(a, b);
}

#[test]
fn cold_resume_does_not_render_cached_text_if_an_artifact_changes_after_refresh() {
    let _home = TestHome::new();
    let (mut session, mut manager, path) = cold_fixture("cold_invalidated", true);
    let stock = wire_receipt(&manager, &session);
    let draft = cold_goal(&manager, &mut session, "Find orchidcluster");
    let selected = draft
        .candidates
        .iter()
        .position(|item| item.text.contains("PINK-42"))
        .unwrap();
    let applied = manager
        .apply_cold_resume(
            &mut session,
            draft,
            COLD_DOMAIN,
            20_000,
            &[selected],
            || true,
        )
        .unwrap();
    assert_eq!(applied.len(), 1);
    assert!(wire_receipt(&manager, &session).contains("PINK-42"));
    assert!(!manager.refresh_cold_resume(&mut session, Some(COLD_DOMAIN)));
    let path = path.unwrap();
    std::fs::write(&path, "changed after refresh").unwrap();
    assert_eq!(wire_receipt(&manager, &session), stock);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(wire_receipt(&manager, &session), stock);
    assert!(manager.refresh_cold_resume(&mut session, Some(COLD_DOMAIN)));
    assert!(!session.has_cold_resume_projection());
}

#[test]
fn rejects_stale_cold_selection_and_missing_originals() {
    let _home = TestHome::new();
    let (mut session, mut manager, path) = cold_fixture("cold_stale", true);
    let stock = wire_receipt(&manager, &session);
    let draft = cold_goal(&manager, &mut session, "Find orchidcluster");
    let selected = draft
        .candidates
        .iter()
        .position(|item| item.text.contains("PINK-42"))
        .unwrap();

    std::fs::remove_file(path.unwrap()).unwrap();
    assert!(
        manager
            .apply_cold_resume(
                &mut session,
                draft,
                COLD_DOMAIN,
                20_000,
                &[selected],
                || true
            )
            .unwrap()
            .is_empty()
    );
    assert_eq!(wire_receipt(&manager, &session), stock);

    let draft = cold_goal(&manager, &mut session, "Find forestcache");
    let selected = draft
        .candidates
        .iter()
        .position(|item| item.text.contains("GREEN-15"))
        .unwrap();
    session.truncate_messages(session.message_count() - 1);
    session.add_message(Role::User, Message::user("Changed question").content);
    assert!(
        manager
            .apply_cold_resume(
                &mut session,
                draft,
                COLD_DOMAIN,
                20_000,
                &[selected],
                || true
            )
            .unwrap()
            .is_empty()
    );
    assert_eq!(wire_receipt(&manager, &session), stock);

    let draft = cold_goal(&manager, &mut session, "Find forestcache");
    let selected = draft
        .candidates
        .iter()
        .position(|item| item.text.contains("GREEN-15"))
        .unwrap();
    manager
        .refresh_native_context(&mut session, false, false, |_| true)
        .unwrap();
    assert!(
        manager
            .apply_cold_resume(
                &mut session,
                draft,
                COLD_DOMAIN,
                20_000,
                &[selected],
                || true
            )
            .unwrap()
            .is_empty()
    );
    assert_eq!(wire_receipt(&manager, &session), stock);
}

#[test]
fn cold_resume_requires_causal_input_budget_and_live_permission() {
    let _home = TestHome::new();
    let (mut session, mut manager, _) = cold_fixture("cold_boundaries", false);
    let stock = wire_receipt(&manager, &session);
    let index = session.message_count();
    let reminder_id = session.add_message_with_display_role(
        Role::User,
        Message::user("Simulated system input").content,
        Some(crate::session::StoredDisplayRole::System),
    );
    assert!(
        manager
            .prepare_cold_resume(&mut session, index, &reminder_id, COLD_DOMAIN, 20_000)
            .is_none()
    );
    let index = session.message_count();
    let id = session.add_message(Role::User, Message::user("Find forestcache").content);
    assert!(
        manager
            .prepare_cold_resume(&mut session, index, &id, COLD_DOMAIN, 16)
            .is_none()
    );
    let draft = manager
        .prepare_cold_resume(&mut session, index, &id, COLD_DOMAIN, 20_000)
        .unwrap();
    let selected = draft
        .candidates
        .iter()
        .position(|item| item.text.contains("GREEN-15"))
        .unwrap();
    let checks = std::cell::Cell::new(0);
    let applied = manager
        .apply_cold_resume(
            &mut session,
            draft,
            COLD_DOMAIN,
            20_000,
            &[selected],
            || {
                let previous = checks.get();
                checks.set(previous + 1);
                previous == 0
            },
        )
        .unwrap();
    assert!(applied.is_empty());
    assert_eq!(wire_receipt(&manager, &session), stock);
    assert!(
        !Session::load(session.id())
            .unwrap()
            .has_cold_resume_projection()
    );
}

#[test]
fn oversize_trial_keeps_first_excerpt_and_open_status_counts_it() {
    let _home = TestHome::new();
    let (mut s, mut m, _) = cold_fixture_with_lines("trial_budget", false, 295);
    let draft = cold_goal(&m, &mut s, "Find PINK-42 and GREEN-15");
    let pick = |key: &str| {
        draft
            .candidates
            .iter()
            .position(|item| item.text.contains(key))
            .unwrap()
    };
    let ranked = [pick("PINK-42"), pick("GREEN-15")];
    let chosen = m
        .apply_cold_resume(&mut s, draft, COLD_DOMAIN, 20_000, &ranked, || true)
        .unwrap();
    assert_eq!(chosen.len(), 1);
    assert!(wire_receipt(&m, &s).contains("PINK-42"));
    let overlay = m.cold_resume_tokens(&s, FORMAT);
    assert!(overlay > 0);
    s.add_message(
        Role::Assistant,
        vec![use_tool("now", "context", json!({"action":"status"}))],
    );
    let block = m.native_context_blocks(&s)[0];
    assert!(m.native_context_block_in_last_request(&s, block));
    let raw = m.native_context_usage(&s, 0).0;
    assert_eq!(
        m.native_context_usage(&s, block.before_tokens).0,
        raw - block.before_tokens + overlay
    );
}
