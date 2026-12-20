use super::super::{OpId, Position, ReplayItem, SeatId, SwarmId, Transcript, TranscriptContent};
use super::{FAIL_SYNC, rewrite};
use std::collections::HashMap;

fn message(text: &str) -> Vec<(String, TranscriptContent)> {
    vec![(
        text.into(),
        TranscriptContent::Message {
            text: text.into(),
            truncated: false,
        },
    )]
}

#[test]
fn failed_sync_never_advances_the_checkpoint_or_wakes_a_subscriber() {
    let dir = tempfile::tempdir().unwrap();
    let swarm = SwarmId(OpId::from_bytes([11; 16]));
    let seat = SeatId(OpId::from_bytes([12; 16]));
    let journal = Transcript::open(dir.path()).unwrap();
    journal.emit_batch(swarm, seat, message("first")).unwrap();
    let before = std::fs::read(journal.journal_path(swarm)).unwrap();
    let mut notices = journal.subscribe();
    FAIL_SYNC.set(true);
    journal.emit_batch(swarm, seat, message("failed")).unwrap();
    assert_eq!(std::fs::read(journal.journal_path(swarm)).unwrap(), before);
    assert!(matches!(
        notices.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    drop(journal);
    let reopened = Transcript::open(dir.path()).unwrap();
    let mut positions = HashMap::from([(seat, Position(1))]);
    assert!(reopened.deliver(swarm, &mut positions, 8).is_empty());
    reopened.emit_batch(swarm, seat, message("after")).unwrap();
    let replay = reopened.deliver(swarm, &mut positions, 8);
    assert!(
        matches!(replay.as_slice(), [
            ReplayItem::TranscriptGap { resume_after: Position(2), .. },
            ReplayItem::TranscriptMessage { position: Position(3), text, .. }
        ] if text == "after"),
        "{replay:?}"
    );
}

#[test]
fn failed_retention_sync_preserves_the_original_journal() {
    let dir = tempfile::tempdir().unwrap();
    let swarm = SwarmId(OpId::from_bytes([13; 16]));
    let seat = SeatId(OpId::from_bytes([14; 16]));
    let journal = Transcript::open(dir.path()).unwrap();
    journal
        .emit_batch(swarm, seat, message("retained"))
        .unwrap();
    let path = journal.journal_path(swarm);
    let original = std::fs::read(&path).unwrap();
    FAIL_SYNC.set(true);
    assert!(rewrite(&path, &journal.state_path(swarm), &Default::default()).is_err());
    assert_eq!(std::fs::read(path).unwrap(), original);
    let reopened = Transcript::open(dir.path()).unwrap();
    assert!(matches!(
        reopened.deliver(swarm, &mut HashMap::new(), 1).as_slice(),
        [ReplayItem::TranscriptMessage { position: Position(1), text, .. }] if text == "retained"
    ));
}

#[test]
fn retaining_only_a_second_seat_keeps_the_first_seats_cursor_after_restart() {
    use super::super::{JournalLine, MAX_RETAINED_ITEMS, TranscriptItem};
    let dir = tempfile::tempdir().unwrap();
    let swarm = SwarmId(OpId::from_bytes([15; 16]));
    let old = SeatId(OpId::from_bytes([16; 16]));
    let active = SeatId(OpId::from_bytes([17; 16]));
    let journal = Transcript::open(dir.path()).unwrap();
    let lines: Vec<_> = (0..=MAX_RETAINED_ITEMS)
        .map(|n| JournalLine {
            source: format!("msg-{n}"),
            item: TranscriptItem {
                seat: if n == 0 { old } else { active },
                position: Position(n.max(1) as u64),
                content: TranscriptContent::Message {
                    text: n.to_string(),
                    truncated: false,
                },
            },
        })
        .collect();
    let path = journal.journal_path(swarm);
    super::append(&path, &lines).unwrap();
    journal.deliver(swarm, &mut HashMap::new(), 1);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap().lines().count(),
        MAX_RETAINED_ITEMS
    );
    drop(journal);

    let reopened = Transcript::open(dir.path()).unwrap();
    let mut positions = HashMap::from([(active, Position(MAX_RETAINED_ITEMS as u64))]);
    let gap = reopened.deliver(swarm, &mut positions, 8);
    assert!(
        matches!(gap.as_slice(), [ReplayItem::TranscriptGap { seat, resume_after: Position(1) }] if *seat == old)
    );
    reopened.emit_batch(swarm, old, message("next")).unwrap();
    let next = reopened.deliver(swarm, &mut positions, 8);
    assert!(
        matches!(next.as_slice(), [ReplayItem::TranscriptMessage { seat, position: Position(2), .. }] if *seat == old)
    );
}
