use super::*;
use crate::message::{ContentBlock, Role};

fn pre_wipe_backups(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.to_string_lossy().contains(".pre-wipe-"))
        .collect()
}

#[test]
fn empty_checkpoint_preserves_and_refuses_to_wipe_large_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot_path = dir.path().join("session_guard.json");
    let journal_path = dir.path().join("session_guard.jsonl");
    let original_snapshot = vec![b'x'; 5 * 1024];
    let original_journal = b"durable journal tail\n";
    std::fs::write(&snapshot_path, &original_snapshot).unwrap();
    std::fs::write(&journal_path, original_journal).unwrap();

    let mut session = Session::create_with_id("session_guard".into(), None, None);
    session.persist_state.snapshot_exists = true;
    session.persist_state.messages_len = 686;

    let error = session
        .checkpoint_snapshot(&snapshot_path, &journal_path, false)
        .unwrap_err();
    assert!(error.to_string().contains("refusing to replace"));
    assert_eq!(std::fs::read(&snapshot_path).unwrap(), original_snapshot);
    assert_eq!(std::fs::read(&journal_path).unwrap(), original_journal);

    let backups = pre_wipe_backups(dir.path());
    assert_eq!(backups.len(), 2);
    assert!(backups.iter().any(|path| {
        path.to_string_lossy().contains(".json.pre-wipe-")
            && std::fs::read(path).unwrap() == original_snapshot
    }));
    assert!(backups.iter().any(|path| {
        path.to_string_lossy().contains(".jsonl.pre-wipe-")
            && std::fs::read(path).unwrap() == original_journal
    }));
}

#[test]
fn stripped_remote_stub_cannot_checkpoint_over_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot_path = dir.path().join("session_stub.json");
    let journal_path = dir.path().join("session_stub.jsonl");
    let original_snapshot = vec![b'x'; 5 * 1024];
    std::fs::write(&snapshot_path, &original_snapshot).unwrap();
    std::fs::write(&journal_path, b"journal tail\n").unwrap();

    let mut session = Session::create_with_id("session_stub".into(), None, None);
    session.persist_state.snapshot_exists = true;
    session.persist_state.messages_len = 3;
    session.strip_transcript_for_remote_client();
    session.mark_reloaded();

    let error = session
        .checkpoint_snapshot(&snapshot_path, &journal_path, false)
        .unwrap_err();
    assert!(error.to_string().contains("transcript-less stub"));
    assert_eq!(std::fs::read(&snapshot_path).unwrap(), original_snapshot);
    assert!(journal_path.exists());
}

#[test]
fn non_empty_shrink_checkpoint_remains_allowed_without_pre_wipe_backup() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot_path = dir.path().join("session_compacted.json");
    let journal_path = dir.path().join("session_compacted.jsonl");
    std::fs::write(&snapshot_path, vec![b'x'; 5 * 1024]).unwrap();
    std::fs::write(&journal_path, b"old journal\n").unwrap();

    let mut session = Session::create_with_id("session_compacted".into(), None, None);
    session.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "retained compacted message".into(),
            cache_control: None,
        }],
    );
    session.persist_state.snapshot_exists = true;
    session.persist_state.messages_len = 2;

    session
        .checkpoint_snapshot(&snapshot_path, &journal_path, false)
        .unwrap();
    assert!(!journal_path.exists());
    assert!(pre_wipe_backups(dir.path()).is_empty());
    let restored: Session = storage::read_json(&snapshot_path).unwrap();
    assert_eq!(restored.messages.len(), 1);
}

#[test]
fn small_empty_snapshot_is_rejected_without_creating_noise_backup() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot_path = dir.path().join("session_small.json");
    let journal_path = dir.path().join("session_small.jsonl");
    let original = b"small metadata stub";
    std::fs::write(&snapshot_path, original).unwrap();

    let mut session = Session::create_with_id("session_small".into(), None, None);
    session.persist_state.snapshot_exists = true;
    session.persist_state.messages_len = 1;

    assert!(
        session
            .checkpoint_snapshot(&snapshot_path, &journal_path, false)
            .is_err()
    );
    assert_eq!(std::fs::read(&snapshot_path).unwrap(), original);
    assert!(pre_wipe_backups(dir.path()).is_empty());
}
