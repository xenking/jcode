use super::*;
use crate::compaction::{CompactionProjection, CompactionReplayFormat, Message};
use serde_json::{Value, json};

const FORMAT: CompactionReplayFormat = CompactionReplayFormat::AppendOnlyText;
const SUMMARY: &str = "Build diagnostics exposed a missing input. Fixed the fixture. Rerun tests.";

struct TestHome {
    _guard: std::sync::MutexGuard<'static, ()>,
    _dir: tempfile::TempDir,
    previous: Option<std::ffi::OsString>,
}

impl TestHome {
    fn new() -> Self {
        let guard = crate::storage::lock_test_env();
        let home = tempfile::tempdir().unwrap();
        let previous = jcode_env::var_os("JCODE_HOME");
        crate::env::set_var("JCODE_HOME", home.path());
        Self {
            _guard: guard,
            _dir: home,
            previous,
        }
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        if let Some(path) = &self.previous {
            crate::env::set_var("JCODE_HOME", path);
        } else {
            crate::env::remove_var("JCODE_HOME");
        }
    }
}

fn use_tool(id: &str, name: &str, input: Value) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input,
        thought_signature: None,
    }
}

fn result(session: &mut Session, id: &str, text: &str, error: bool) {
    session.add_message(Role::User, Message::tool_result(id, text, error).content);
}

fn pair(session: &mut Session, id: &str, tool: &str, text: &str, error: bool) {
    session.add_message(
        Role::Assistant,
        vec![use_tool(id, tool, json!({"intent":"collect diagnostics"}))],
    );
    result(session, id, text, error);
}

fn fixture(id: &str) -> Session {
    let mut session = Session::create_with_id(format!("session_native_context_{id}"), None, None);
    session.add_message(
        Role::User,
        Message::user("Keep this user instruction.").content,
    );
    session.add_message(
        Role::Assistant,
        vec![
            ContentBlock::ReasoningTrace {
                text: "history only".into(),
            },
            use_tool("old-build", "bash", json!({"command":"build"})),
        ],
    );
    result(
        &mut session,
        "old-build",
        &"old diagnostics produced a build error\n".repeat(300),
        true,
    );
    pair(
        &mut session,
        "previous",
        "read",
        "retain older protected group",
        false,
    );
    pair(
        &mut session,
        "newest",
        "grep",
        "retain newest protected group",
        false,
    );
    session
}

fn proposal(manager: &CompactionManager, session: &Session, offer: &FoldOffer) -> FoldReceipt {
    manager
        .prepare_native_fold(
            session,
            &offer.candidate,
            "Build",
            SUMMARY,
            &[offer.sources[1].clone()],
            |_| true,
        )
        .unwrap()
}

fn fold_call(id: &str, offer: &FoldOffer) -> ContentBlock {
    use_tool(
        id,
        "context",
        json!({
            "action":"fold", "candidate":offer.candidate, "topic":"Build", "summary": SUMMARY,
            "evidence":[offer.sources[1]], "intent":"free context"
        }),
    )
}

fn carrier(session: &mut Session, id: &str, offer: &FoldOffer) {
    session.add_message(Role::Assistant, vec![fold_call(id, offer)]);
}

fn inspection(manager: &CompactionManager, session: &Session) -> CompactionProjection {
    manager.inspect_provider_messages(
        session,
        &session.messages_for_provider_uncached(),
        true,
        FORMAT,
    )
}

fn tool_ids(messages: &[Message]) -> Vec<&str> {
    messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn warm_receipt_survives_restart_and_cold_replay_preserves_the_canonical_history() {
    let _home = TestHome::new();
    let mut session = fixture("replay");
    let mut manager = CompactionManager::new();
    let offer = manager.native_context_offers(&session).remove(0);
    assert_eq!(offer.sources.len(), 2);
    assert_eq!(resolve_event(&session, &offer.sources[1]), Some(2));
    let carrier_index = session.message_count();
    let mut carrier_content = Message::assistant_text("I will fold the old build diagnostics.")
        .content
        .to_vec();
    carrier_content.push(fold_call("fold", &offer));
    session.add_message(Role::Assistant, carrier_content.clone());
    let receipt = proposal(&manager, &session, &offer);
    assert!(
        !manager
            .refresh_native_context(&mut session, true, true, |_| true)
            .unwrap()
    );
    assert!(!session.has_native_context_blocks());
    result(&mut session, "fold", &receipt.text(), false);
    assert!(
        !manager
            .refresh_native_context(&mut session, true, false, |_| true)
            .unwrap()
    );
    assert!(!manager.native_context_blocks(&session)[0].applied());
    let stock_tokens = manager.native_context_projected_tokens(&inspection(&manager, &session));

    let mut session = Session::load(session.id()).unwrap();
    let mut manager = CompactionManager::new();
    assert!(
        !manager
            .refresh_native_context(&mut session, true, false, |_| true)
            .unwrap()
    );
    assert!(
        manager
            .refresh_native_context(&mut session, true, true, |_| true)
            .unwrap()
    );
    assert_eq!(session.message_count(), 9);
    assert_eq!(manager.compacted_count, 0);
    assert_eq!(
        manager.native_context_blocks(&session)[0].summary(&session),
        Some(SUMMARY)
    );
    assert_eq!(
        tool_ids(&session.messages_for_provider_uncached()),
        ["old-build", "previous", "newest", "fold"]
    );
    assert_eq!(resolve_event(&session, &offer.sources[1]), Some(2));

    let inspected = inspection(&manager, &session);
    assert_eq!(
        session
            .message_at(carrier_index)
            .unwrap()
            .content
            .as_slice(),
        carrier_content
    );
    assert_eq!(
        inspected.messages[carrier_index - 2].content.as_slice(),
        carrier_content
    );
    assert_eq!(
        tool_ids(&inspected.messages),
        ["previous", "newest", "fold"]
    );
    assert!(manager.native_context_projected_tokens(&inspected) < stock_tokens);
    assert_eq!(
        tool_ids(
            &manager
                .messages_for_api_session(&mut session, true, FORMAT)
                .messages
        ),
        ["previous", "newest", "fold"]
    );
    let materialized = session.messages_for_provider_uncached();
    let mut other = materialized.clone();
    other[0] = Message::user("Different caller-history prefix");
    assert_eq!(
        tool_ids(
            &manager
                .messages_for_api_session_with(&mut session, &other, true, FORMAT)
                .messages
        ),
        ["old-build", "previous", "newest", "fold"]
    );
    assert_eq!(
        tool_ids(
            &manager
                .messages_for_api_session_with(&mut session, &materialized, true, FORMAT)
                .messages
        ),
        ["previous", "newest", "fold"]
    );
    assert!(
        !manager
            .refresh_native_context(&mut session, true, true, |_| true)
            .unwrap()
    );
    assert_eq!(manager.native_context_blocks(&session).len(), 1);

    let mut session = Session::load(session.id()).unwrap();
    let mut resumed = CompactionManager::new();
    assert!(
        resumed
            .refresh_native_context(&mut session, true, false, |_| true)
            .unwrap()
    );
    assert_eq!(
        tool_ids(&inspection(&resumed, &session).messages),
        ["previous", "newest", "fold"]
    );
    resumed.set_active_model(Some("different-provider"), Some("different-model"));
    assert_eq!(
        tool_ids(&inspection(&resumed, &session).messages)[0],
        "old-build"
    );
    assert!(
        resumed
            .refresh_native_context(&mut session, true, false, |_| true)
            .unwrap()
    );
    assert_eq!(
        tool_ids(&inspection(&resumed, &session).messages)[0],
        "old-build"
    );
}

#[test]
fn stale_and_cross_session_candidates_reject_and_fork_sources_stay_scoped() {
    let mut session = fixture("stale");
    let manager = CompactionManager::new();
    let offer = manager.native_context_offers(&session).remove(0);
    let mut fork = Session::create_with_id(
        "session_native_context_fork".into(),
        Some(session.id().to_owned()),
        None,
    );
    fork.inherit_history(&session);
    assert!(manager.native_context_offers(&fork).is_empty());
    assert_eq!(resolve_event(&fork, &offer.sources[1]), None);
    let mut edited: Vec<_> = session.iter_messages_from(0).cloned().collect();
    edited[0].content = Message::user("Edited canonical user instruction").content;
    session.replace_messages(edited);
    assert!(
        manager
            .prepare_native_fold(
                &session,
                &offer.candidate,
                "Build",
                SUMMARY,
                &offer.sources,
                |_| true,
            )
            .is_err()
    );
}

#[test]
fn duplicate_wrong_or_error_carriers_never_hide_sources() {
    let _home = TestHome::new();
    for (suffix, error, text) in [("error", true, false), ("fake", false, true)] {
        let mut session = fixture(suffix);
        let mut manager = CompactionManager::new();
        let offer = manager.native_context_offers(&session).remove(0);
        let mut receipt = proposal(&manager, &session, &offer);
        carrier(&mut session, "fold", &offer);
        if text {
            receipt.before_tokens += 1;
        }
        result(&mut session, "fold", &receipt.text(), error);
        assert!(
            !manager
                .refresh_native_context(&mut session, true, true, |_| true)
                .unwrap()
        );
        assert_eq!(
            tool_ids(&inspection(&manager, &session).messages),
            ["old-build", "previous", "newest", "fold"]
        );
    }
}

#[test]
fn mixed_signed_or_unbound_text_carriers_keep_sources_on_restart() {
    let _home = TestHome::new();
    for (id, signed, extra_call) in [
        ("text-batch", false, true),
        ("text-signed", true, false),
        ("text-unbound", false, false),
    ] {
        let mut session = fixture(id);
        let manager = CompactionManager::new();
        let offer = manager.native_context_offers(&session).remove(0);
        let receipt = proposal(&manager, &session, &offer);
        let mut call = fold_call("fold", &offer);
        if let ContentBlock::ToolUse {
            thought_signature, ..
        } = &mut call
        {
            *thought_signature = signed.then(|| "opaque".into());
        }
        let mut content = Message::assistant_text("I will fold the old build diagnostics.")
            .content
            .to_vec();
        content.push(call);
        if extra_call {
            content.push(use_tool("extra", "read", json!({})));
        }
        session.add_message(Role::Assistant, content);
        result(&mut session, "fold", &receipt.text(), false);
        if extra_call {
            result(&mut session, "extra", "read result", false);
        }
        session.save().unwrap();

        let mut session = Session::load(session.id()).unwrap();
        let mut manager = CompactionManager::new();
        assert!(
            !manager
                .refresh_native_context(&mut session, true, true, |_| true)
                .unwrap()
        );
        assert!(manager.native_context_blocks(&session).is_empty());
        assert_eq!(
            tool_ids(&inspection(&manager, &session).messages)[0],
            "old-build"
        );
    }
}

#[test]
fn edited_text_carrier_cannot_reuse_its_receipt() {
    let _home = TestHome::new();
    for (id, acknowledged) in [("edited-before-ack", false), ("edited-after-ack", true)] {
        let mut session = fixture(id);
        let mut manager = CompactionManager::new();
        let offer = manager.native_context_offers(&session).remove(0);
        let carrier_index = session.message_count();
        let mut content = Message::assistant_text("I will fold the old build diagnostics.")
            .content
            .to_vec();
        content.push(fold_call("fold", &offer));
        session.add_message(Role::Assistant, content);
        let receipt = proposal(&manager, &session, &offer);
        result(&mut session, "fold", &receipt.text(), false);
        if acknowledged {
            assert!(
                manager
                    .refresh_native_context(&mut session, true, true, |_| true)
                    .unwrap()
            );
        }
        let mut rows: Vec<_> = session.iter_messages_from(0).cloned().collect();
        let mut content = Message::assistant_text("Edited assistant text.")
            .content
            .to_vec();
        content.push(fold_call("fold", &offer));
        rows[carrier_index].content = content.into();
        session.replace_messages(rows);
        session.save().unwrap();

        let mut session = Session::load(session.id()).unwrap();
        let mut manager = CompactionManager::new();
        for _ in 0..3 {
            assert!(
                !manager
                    .refresh_native_context(&mut session, true, true, |_| true)
                    .unwrap()
            );
            assert!(manager.native_context_blocks(&session).is_empty());
            assert_eq!(
                tool_ids(&inspection(&manager, &session).messages)[0],
                "old-build"
            );
        }
    }
}

#[test]
fn signed_suffix_partial_and_parallel_batches_protect_canonical_replay() {
    let _home = TestHome::new();
    let mut session = fixture("parallel");
    let mut manager = CompactionManager::new();
    let offer = manager.native_context_offers(&session).remove(0);
    let receipt = proposal(&manager, &session, &offer);
    carrier(&mut session, "fold", &offer);
    result(&mut session, "fold", &receipt.text(), false);
    session.add_message(
        Role::Assistant,
        vec![
            use_tool("parallel-a", "read", json!({})),
            use_tool("parallel-b", "grep", json!({})),
        ],
    );
    result(&mut session, "parallel-b", "second came back first", false);
    assert!(
        !manager
            .refresh_native_context(&mut session, true, true, |_| true)
            .unwrap()
    );
    assert!(!session.has_native_context_blocks());
    result(&mut session, "parallel-a", "first came back second", false);
    assert!(
        manager
            .refresh_native_context(&mut session, true, true, |_| true)
            .unwrap()
    );
    let ids = tool_ids(&inspection(&manager, &session).messages)
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        ["previous", "newest", "fold", "parallel-a", "parallel-b"]
    );

    session.add_message(
        Role::Assistant,
        vec![ContentBlock::AnthropicThinking {
            thinking: "provider-bound".into(),
            signature: "opaque".into(),
        }],
    );
    assert_eq!(
        tool_ids(&inspection(&manager, &session).messages)[0],
        "old-build"
    );
    assert!(
        manager
            .refresh_native_context(&mut session, true, false, |_| true)
            .unwrap()
    );
    assert!(!manager.has_native_context_projection());
}

#[test]
fn overlapping_checkpoint_permission_loss_and_rewind_restore_stock_view() {
    let _home = TestHome::new();
    let mut session = fixture("rollback");
    let mut manager = CompactionManager::new();
    let offer = manager.native_context_offers(&session).remove(0);
    let receipt = proposal(&manager, &session, &offer);
    carrier(&mut session, "fold", &offer);
    result(&mut session, "fold", &receipt.text(), false);
    assert!(
        manager
            .refresh_native_context(&mut session, true, true, |_| true)
            .unwrap()
    );
    let shadowed = session.message_at(2).unwrap().content.clone();
    manager.compacted_count = 2;
    assert!(
        inspection(&manager, &session)
            .messages
            .iter()
            .any(|message| message.content.shares_storage_with(&shadowed))
    );
    assert!(
        manager
            .refresh_native_context(&mut session, false, false, |_| true)
            .unwrap()
    );
    manager.compacted_count = 0;
    assert_eq!(
        tool_ids(&inspection(&manager, &session).messages)[0],
        "old-build"
    );
    session.truncate_messages(7);
    assert!(manager.native_context_blocks(&session).is_empty());
    assert!(
        !manager
            .refresh_native_context(&mut session, true, true, |_| true)
            .unwrap()
    );
    assert_eq!(
        tool_ids(&inspection(&manager, &session).messages)[0],
        "old-build"
    );
}

#[test]
fn unavailable_originals_and_persistence_failure_do_not_publish() {
    let _home = TestHome::new();
    let mut session = fixture("missing");
    let mut rows: Vec<_> = session.iter_messages_from(0).cloned().collect();
    let handle = format!("result:{}", "a".repeat(64));
    rows[2].content = Message::tool_result(
        "old-build",
        &format!(
            "Context digest (16000 bytes): {handle}. Use read_result.\n{}",
            "preview lines\n".repeat(300)
        ),
        false,
    )
    .content;
    session.replace_messages(rows);
    let mut manager = CompactionManager::new();
    let offer = manager.native_context_offers(&session).remove(0);
    assert!(
        manager
            .prepare_native_fold(
                &session,
                &offer.candidate,
                "Build",
                SUMMARY,
                &offer.sources,
                |_| false,
            )
            .is_err()
    );
    let receipt = proposal(&manager, &session, &offer);
    carrier(&mut session, "fold", &offer);
    result(&mut session, "fold", &receipt.text(), false);
    assert!(
        !manager
            .refresh_native_context(&mut session, true, true, |_| false)
            .unwrap()
    );
    let path = crate::session::session_path(session.id()).unwrap();
    std::fs::create_dir_all(&path).unwrap();
    assert!(
        manager
            .refresh_native_context(&mut session, true, true, |key| key == handle)
            .is_err()
    );
    assert!(!session.has_native_context_blocks());
    assert_eq!(
        tool_ids(&inspection(&manager, &session).messages)[0],
        "old-build"
    );

    std::fs::remove_dir(path).unwrap();
    assert!(
        manager
            .refresh_native_context(&mut session, true, true, |key| key == handle)
            .unwrap()
    );
    assert!(manager.native_context_blocks(&session)[0].applied());
    let mut snapshot = serde_json::to_value(&session).unwrap();
    assert_eq!(
        snapshot["native_context"]["blocks"][0]["result_handles"],
        json!([handle])
    );
    snapshot["native_context"]["blocks"][0]["result_handles"] = json!([]);
    let mut corrupt: Session = serde_json::from_value(snapshot).unwrap();
    let mut resumed = CompactionManager::new();
    resumed
        .refresh_native_context(&mut corrupt, true, true, |_| false)
        .unwrap();
    assert!(!resumed.has_native_context_projection());
    assert_eq!(
        tool_ids(&inspection(&resumed, &corrupt).messages)[0],
        "old-build"
    );
    assert!(
        manager
            .refresh_native_context(&mut session, true, false, |_| false)
            .unwrap()
    );
    assert!(!manager.native_context_blocks(&session)[0].applied());
    assert_eq!(
        tool_ids(&inspection(&manager, &session).messages)[0],
        "old-build"
    );
    assert!(
        !manager
            .refresh_native_context(&mut session, true, false, |_| true)
            .unwrap()
    );
    assert!(!manager.has_native_context_projection());
}

#[test]
fn independent_blocks_keep_their_own_carriers_and_overlap_is_rejected() {
    let _home = TestHome::new();
    let mut session = fixture("independent");
    let mut manager = CompactionManager::new();
    session.add_message(Role::User, Message::user("Start a separate phase.").content);
    pair(
        &mut session,
        "other-build",
        "bash",
        &"other build succeeded with a warning
"
        .repeat(250),
        false,
    );
    pair(
        &mut session,
        "other-previous",
        "read",
        "retain previous",
        false,
    );
    pair(
        &mut session,
        "other-current",
        "grep",
        "retain current",
        false,
    );

    let offers = manager.native_context_offers(&session);
    assert_eq!(offers.len(), 2);
    let first = proposal(&manager, &session, &offers[0]);
    let second = proposal(&manager, &session, &offers[1]);
    for (name, offer, receipt) in [
        ("fold1", &offers[0], &first),
        ("fold2", &offers[1], &second),
        ("repeat1", &offers[0], &first),
    ] {
        carrier(&mut session, name, offer);
        result(&mut session, name, &receipt.text(), false);
    }

    assert!(
        manager
            .refresh_native_context(&mut session, true, true, |_| true)
            .unwrap()
    );
    let blocks = manager.native_context_blocks(&session);
    assert_eq!(blocks.len(), 2);
    assert!(
        blocks
            .iter()
            .all(|block| manager.native_context_block_effective(&session, block))
    );
    assert!(
        manager
            .prepare_native_fold(
                &session,
                &offers[0].candidate,
                "Build",
                SUMMARY,
                &offers[0].sources,
                |_| true,
            )
            .is_err()
    );
    assert_eq!(
        tool_ids(&inspection(&manager, &session).messages),
        [
            "other-previous",
            "other-current",
            "fold1",
            "fold2",
            "repeat1"
        ]
    );
}

#[test]
fn budget_discounts_only_the_authorized_replay() {
    let _home = TestHome::new();
    let mut session = fixture("budget");
    let mut manager = CompactionManager::new();
    let offer = manager.native_context_offers(&session).remove(0);
    let receipt = proposal(&manager, &session, &offer);
    carrier(&mut session, "fold", &offer);
    result(&mut session, "fold", &receipt.text(), false);

    let stock = manager.token_estimate_with(session.provider_messages());
    assert!(
        !manager
            .refresh_native_context(&mut session, true, false, |_| true)
            .unwrap()
    );
    assert_eq!(
        manager.token_estimate_for_session(&mut session, FORMAT),
        stock
    );
    let earlier = inspection(&manager, &session);
    assert!(
        manager
            .refresh_native_context(&mut session, true, true, |_| true)
            .unwrap()
    );
    let after = inspection(&manager, &session);
    let removed = manager.native_context_projected_tokens(&earlier)
        - manager.native_context_projected_tokens(&after);
    assert!(removed > 0);
    assert_eq!(
        manager.token_estimate_for_session(&mut session, FORMAT),
        stock - removed
    );
    assert_eq!(
        manager.token_estimate_for_session(&mut session, CompactionReplayFormat::OpenAiResponses),
        stock,
    );

    let mut hosted = session.clone();
    hosted.use_external_store();
    assert_eq!(
        manager.token_estimate_for_session(&mut hosted, FORMAT),
        stock
    );
    assert_eq!(
        tool_ids(&inspection(&manager, &hosted).messages)[0],
        "old-build"
    );

    session.add_message(Role::User, Message::user("A later request").content);
    let appended = manager.token_estimate_with(session.provider_messages());
    assert!(
        !manager
            .refresh_native_context(&mut session, true, false, |_| true)
            .unwrap()
    );
    assert_eq!(
        manager.token_estimate_for_session(&mut session, FORMAT),
        appended - removed
    );

    assert!(
        manager
            .refresh_native_context(&mut session, false, false, |_| true)
            .unwrap()
    );
    assert_eq!(
        manager.token_estimate_for_session(&mut session, FORMAT),
        appended
    );
    assert_eq!(
        tool_ids(&inspection(&manager, &session).messages)[0],
        "old-build"
    );
}

#[test]
fn append_only_turns_reuse_the_event_index_until_a_verified_row_changes() {
    let _home = TestHome::new();
    let mut session = fixture("incremental_index");
    let mut history = History::default();
    history.update(&session);
    let first = history.events[0];
    // A sentinel in the derived index detects even a byte-identical rescan.
    // Leave the transcript and the rolling prefix hashes intact.
    history.events[0] = [0; 32];
    assert_ne!(first, [0; 32]);
    let output = "test fixture output\n".repeat(512);
    for turn in 0..256 {
        pair(
            &mut session,
            &format!("test-{turn}"),
            "bash",
            &output,
            false,
        );
        history.update(&session);
        assert_eq!(history.events[0], [0; 32]);
        assert_eq!(history.events.len(), session.message_count());
        assert!(history.boundary(session.message_count()));
    }
    let end = session.message_count();
    let previous = history.prefix(end).copied();
    session.rename_last_message("revised-tail".into());
    history.update(&session);
    assert_eq!(history.events[0], first);
    assert_ne!(history.prefix(end).copied(), previous);
    let mut cold = History::default();
    cold.update(&session);
    assert_eq!(history.events, cold.events);
    assert_eq!(history.prefix(end), cold.prefix(end));
}

#[test]
fn warm_replay_survives_suffix_metadata_edits_until_its_verified_prefix_changes() {
    let _home = TestHome::new();
    let mut session = fixture("appended_suffix");
    let mut manager = CompactionManager::new();
    let offer = manager.native_context_offers(&session).remove(0);
    let receipt = proposal(&manager, &session, &offer);
    carrier(&mut session, "fold", &offer);
    result(&mut session, "fold", &receipt.text(), false);
    assert!(
        manager
            .refresh_native_context(&mut session, true, true, |_| true)
            .unwrap()
    );

    session.add_message_with_display_role(
        Role::User,
        Message::user("An inbound swarm message.").content,
        Some(crate::session::StoredDisplayRole::Swarm),
    );
    session.add_message_with_display_role(
        Role::User,
        Message::user("Delivery complete.").content,
        Some(crate::session::StoredDisplayRole::System),
    );
    session.rename_last_message("queued:swarm-reply".into());
    assert_eq!(
        tool_ids(&inspection(&manager, &session).messages),
        ["previous", "newest", "fold"]
    );
    assert!(
        !manager
            .refresh_native_context(&mut session, true, false, |_| true)
            .unwrap()
    );

    session.rename_last_message("queued:changed-confirmed-identity".into());
    assert_eq!(
        tool_ids(&inspection(&manager, &session).messages)[0],
        "old-build"
    );
    assert!(
        manager
            .refresh_native_context(&mut session, true, false, |_| true)
            .unwrap()
    );
    assert!(!manager.has_native_context_projection());
}

#[test]
fn status_reports_last_request_during_an_open_tool_group() {
    let _home = TestHome::new();
    let mut session = fixture("status_open_tool");
    let mut manager = CompactionManager::new();
    let offer = manager.native_context_offers(&session).remove(0);
    let receipt = proposal(&manager, &session, &offer);
    carrier(&mut session, "fold", &offer);
    result(&mut session, "fold", &receipt.text(), false);
    assert!(
        manager
            .refresh_native_context(&mut session, true, true, |_| true)
            .unwrap()
    );

    session.add_message(
        Role::Assistant,
        vec![use_tool("status", "context", json!({"action":"status"}))],
    );
    let block = manager.native_context_blocks(&session)[0].clone();
    assert!(manager.native_context_block_in_last_request(&session, &block));
    assert!(!manager.native_context_block_effective(&session, &block));
    assert_eq!(
        tool_ids(&inspection(&manager, &session).messages)[0],
        "old-build"
    );

    let mut edited = session.clone();
    let mut rows: Vec<_> = session.iter_messages_from(0).cloned().collect();
    rows[0].content = Message::user("Changed earlier history.").content;
    edited.replace_messages(rows);
    assert!(!manager.native_context_block_in_last_request(&edited, &block));
    manager.set_active_model(Some("different-provider"), Some("different-model"));
    assert!(!manager.native_context_block_in_last_request(&session, &block));
}

#[test]
fn corrupt_optional_ledger_preserves_a_valid_transcript() {
    let _home = TestHome::new();
    let session = fixture("corrupt_ledger");
    let mut snapshot = serde_json::to_value(&session).unwrap();
    assert!(snapshot.get("native_context").is_none());
    snapshot["native_context"] = json!({"version": 1, "blocks": [{"range":"invalid"}]});
    let mut recovered: Session = serde_json::from_value(snapshot).unwrap();
    assert!(!recovered.has_native_context_blocks());
    assert_eq!(recovered.message_count(), session.message_count());
    assert_eq!(
        tool_ids(recovered.provider_messages()),
        ["old-build", "previous", "newest"]
    );
}

#[test]
fn competing_reduction_is_skipped_only_while_the_verified_request_fits() {
    let _home = TestHome::new();
    let mut session = fixture("measured_occupancy");
    let mut manager = CompactionManager::new();
    let offer = manager.native_context_offers(&session).remove(0);
    let receipt = proposal(&manager, &session, &offer);
    carrier(&mut session, "fold", &offer);
    result(&mut session, "fold", &receipt.text(), false);
    let now = std::time::SystemTime::now();
    manager
        .refresh_native_context(&mut session, true, false, |_| true)
        .unwrap();
    assert!(!manager.native_context_fits(&mut session, FORMAT, now, Some(30)));
    manager
        .refresh_native_context(&mut session, true, true, |_| true)
        .unwrap();
    let projected = manager.token_estimate_for_session(&mut session, FORMAT);
    manager.compaction_threshold_override = Some(projected + 1);
    assert!(manager.native_context_fits(&mut session, FORMAT, now, Some(30)));
    assert!(!manager.native_context_fits(
        &mut session,
        CompactionReplayFormat::OpenAiResponses,
        now,
        None
    ));
    manager.compaction_threshold_override = Some(projected);
    assert!(!manager.native_context_fits(&mut session, FORMAT, now, Some(30)));
    manager.compaction_threshold_override = None;
    manager
        .refresh_native_context(&mut session, false, false, |_| true)
        .unwrap();
    assert!(!manager.native_context_fits(&mut session, FORMAT, now, Some(30)));
}

#[test]
fn cold_target_checks_surviving_blocks_in_all_compaction_modes() {
    use crate::config::CompactionMode;
    let _home = TestHome::new();
    let mut session = fixture("surviving_cold_fold");
    let mut manager = CompactionManager::new();
    let offer = manager.native_context_offers(&session).remove(0);
    let receipt = proposal(&manager, &session, &offer);
    carrier(&mut session, "fold", &offer);
    result(&mut session, "fold", &receipt.text(), false);
    let now = std::time::SystemTime::now();
    manager.last_response_at = Some(now - std::time::Duration::from_secs(45));
    manager.compaction_config.snapcompact = true;
    manager.compaction_config.snapcompact_cache_expiry = true;
    for cutoff in [0, 1] {
        manager.compacted_count = cutoff;
        manager
            .refresh_native_context(&mut session, true, true, |_| true)
            .unwrap();
        let occupied = manager
            .native_context_occupancy(&mut session, FORMAT)
            .unwrap();
        manager.compaction_config.cache_expiry_threshold_tokens = occupied + 1;
        assert_eq!(
            manager.cache_expiry_request_target(session.provider_messages(), now, Some(30)),
            Some(occupied + 1)
        );
        for mode in [
            CompactionMode::Proactive,
            CompactionMode::Semantic,
            CompactionMode::Reactive,
        ] {
            manager.mode = mode;
            assert!(manager.native_context_fits(&mut session, FORMAT, now, Some(30)));
        }
        manager.compaction_config.cache_expiry_threshold_tokens = occupied;
        assert!(!manager.native_context_fits(&mut session, FORMAT, now, Some(30)));
    }
    manager.compacted_count = 3;
    manager
        .refresh_native_context(&mut session, true, true, |_| true)
        .unwrap();
    assert!(
        manager
            .native_context_occupancy(&mut session, FORMAT)
            .is_none()
    );
}

#[test]
fn invite_at_a_large_completed_stage_once_even_after_restart() {
    let _home = TestHome::new();
    let mut session = fixture("opportunity");
    let manager = CompactionManager::new();
    assert!(manager.native_stage_hint(&session).is_none());
    pair(
        &mut session,
        "more",
        "read",
        &"documentation word ".repeat(6000),
        false,
    );
    pair(&mut session, "tail1", "read", "tail1", false);
    pair(&mut session, "tail2", "read", "tail2", false);
    assert!(manager.native_stage_hint(&session).is_none());
    session.add_message(Role::User, Message::user("Start the next stage").content);
    let hint = manager.native_stage_hint(&session).unwrap();
    session.add_message(Role::User, Message::user(hint).content);
    session.add_message(Role::User, Message::user("Continue").content);
    assert!(manager.native_stage_hint(&session).is_none());
    session.save().unwrap();
    let resumed = Session::load(session.id()).unwrap();
    assert!(
        CompactionManager::new()
            .native_stage_hint(&resumed)
            .is_none()
    );
}

#[test]
fn manual_status_suppresses_nudges_and_exec_requires_confirmed_ledger() {
    let _home = TestHome::new();
    let mut session = fixture("exec_grant");
    let manager = CompactionManager::new();
    let start = session.message_count();
    pair(
        &mut session,
        "pending",
        "exec",
        &"output ".repeat(4000),
        false,
    );
    pair(&mut session, "read1", "read", &"docs ".repeat(9000), false);
    pair(&mut session, "tail1", "read", "tail1", false);
    pair(&mut session, "tail2", "read", "tail2", false);
    assert!(
        !manager
            .native_context_offers(&session)
            .iter()
            .any(|offer| offer
                .sources
                .iter()
                .any(|source| resolve_event(&session, source) == Some(start)))
    );
    session.add_message(
        Role::Assistant,
        vec![use_tool("manual", "context", json!({"action":"status"}))],
    );
    result(&mut session, "manual", "{}", false);
    session.add_message(Role::User, Message::user("Next").content);
    assert!(manager.native_stage_hint(&session).is_none());
}

const COLD_DOMAIN: [u8; 32] = [9; 32];

fn cold_fixture(
    id: &str,
    artifact: bool,
) -> (Session, CompactionManager, Option<std::path::PathBuf>) {
    use sha2::Digest as _;
    let mut session = Session::create_with_id(format!("session_native_context_{id}"), None, None);
    session.add_message(
        Role::User,
        Message::user("Keep src/current.rs and preserve the active decision.").content,
    );
    let old = format!(
        "orchidcluster validation key PINK-42\n{}",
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
            "forestcache validation key GREEN-15\n{}",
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
