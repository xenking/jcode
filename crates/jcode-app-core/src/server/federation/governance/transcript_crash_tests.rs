use std::{path::PathBuf, sync::Arc, time::Duration};

use jcode_federation_types::{
    OpId,
    governance::{Position, ReplayItem, Reply, Request, SeatId, SeatSelector, TranscriptResume},
};
use tokio::{io::DuplexStream, task::JoinHandle};

use super::Governance;
use super::tests::CLIENT;
use super::transcript_emission_tests::{
    Harness, Scripted, await_done, collect_turn, context, harness, insert_member, next_transcript,
    submit_send, text_turn,
};

fn item_position(item: &ReplayItem) -> Option<Position> {
    match item {
        ReplayItem::TranscriptPrompt { position, .. }
        | ReplayItem::TranscriptMessage { position, .. }
        | ReplayItem::TranscriptToolCall { position, .. }
        | ReplayItem::TranscriptTurnEnd { position, .. }
        | ReplayItem::TranscriptTurnError { position, .. }
        | ReplayItem::TranscriptUsage { position, .. } => Some(*position),
        _ => None,
    }
}

fn last_position(items: &[ReplayItem]) -> Position {
    items
        .iter()
        .filter_map(item_position)
        .max()
        .unwrap_or(Position(0))
}

async fn subscribe_from(
    gov: &Arc<Governance>,
    swarm: jcode_federation_types::governance::SwarmId,
    seat: SeatId,
    after: Position,
) -> (DuplexStream, JoinHandle<anyhow::Result<()>>) {
    let Reply::Snapshot(snapshot) =
        super::tests::request(gov, CLIENT, Request::Inspect { swarm }).await
    else {
        panic!("expected a snapshot");
    };
    let request = Request::Subscribe {
        swarm,
        after: snapshot.cursor,
        transcript: vec![TranscriptResume { seat, after }],
    };
    super::tests::stream(gov, CLIENT, &request).await
}

fn journal_path(
    home: &std::path::Path,
    swarm: jcode_federation_types::governance::SwarmId,
) -> PathBuf {
    home.join("governance")
        .join("transcript")
        .join(format!("{}.jsonl", swarm.0))
}

#[allow(clippy::await_holding_lock)]
async fn truncated_tail_case(mid_record: bool) {
    let _lock = crate::storage::lock_test_env();
    let provider = Scripted::new(vec![
        text_turn("before the crash", 1, 1),
        text_turn("after the restart", 2, 2),
    ]);
    let mut h = harness(provider).await;
    let selector = SeatSelector {
        swarm: h.swarm,
        seat: h.seat,
    };
    let (mut reader, task) =
        super::transcript_emission_tests::subscribe(&h.gov, &h.session, h.swarm).await;
    submit_send(
        &h.gov,
        selector,
        OpId::from_bytes([0x61; 16]),
        "before the crash",
    )
    .await;
    await_done(&mut h.events).await;
    let before = collect_turn(&mut reader).await;
    task.abort();
    let _ = task.await;
    drop(reader);
    let emitted = last_position(&before);
    assert!(
        emitted.0 >= 3,
        "the first turn must emit several records: {before:?}"
    );
    let cut_records = (emitted.0 as usize / 2).max(1);

    let Harness {
        home,
        agent,
        sessions,
        gov,
        swarm,
        seat,
        session,
        ..
    } = h;
    let journal = journal_path(home.path(), swarm);
    let data = std::fs::read(&journal).expect("journal exists");
    let boundary = data
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'\n')
        .nth(cut_records - 1)
        .map(|(index, _)| index + 1)
        .expect("enough journal records to cut");
    let offset = if mid_record {
        let next_len = data[boundary..]
            .iter()
            .position(|byte| *byte == b'\n')
            .expect("next record line");
        assert!(
            next_len > 2,
            "next record must be long enough to cut inside"
        );
        boundary + next_len / 2
    } else {
        boundary
    };
    std::fs::OpenOptions::new()
        .write(true)
        .open(&journal)
        .unwrap()
        .set_len(offset as u64)
        .unwrap();

    drop(gov);
    tokio::time::sleep(Duration::from_millis(50)).await;
    super::transcript::reset_for_test();
    let gov = Governance::open(home.path(), sessions, context()).unwrap();
    let mut events = insert_member(&gov, &session).await;

    // A subscriber resumes from before the cut and must see the surviving
    // records, a gap covering exactly the lost positions, then new records.
    let after = Position(1);
    let (mut reader, task) = subscribe_from(&gov, swarm, seat, after).await;
    let expected_survivors: Vec<ReplayItem> = before
        .iter()
        .filter(|item| {
            item_position(item)
                .is_some_and(|position| position > after && position.0 <= cut_records as u64)
        })
        .cloned()
        .collect();
    for expected in &expected_survivors {
        let got = next_transcript(&mut reader).await;
        assert_eq!(&got, expected, "surviving record after the cut");
    }
    let gap = next_transcript(&mut reader).await;
    assert!(
        matches!(gap, ReplayItem::TranscriptGap { seat: gap_seat, resume_after } if gap_seat == seat && resume_after == emitted),
        "gap must cover exactly the missing positions up to {emitted:?}: {gap:?}"
    );

    submit_send(
        &gov,
        SeatSelector { swarm, seat },
        OpId::from_bytes([0x62; 16]),
        "after the restart",
    )
    .await;
    await_done(&mut events).await;
    let mut seen: Vec<Position> = expected_survivors
        .iter()
        .filter_map(item_position)
        .collect();
    let first_new = next_transcript(&mut reader).await;
    let position = item_position(&first_new).expect("first new record has a position");
    assert_eq!(
        position,
        emitted.next(),
        "new records continue after the lost positions without reuse: {first_new:?}"
    );
    assert!(
        matches!(&first_new, ReplayItem::TranscriptPrompt { text, .. } if text.contains("after the restart")),
        "{first_new:?}"
    );
    seen.push(position);
    loop {
        let item = next_transcript(&mut reader).await;
        let Some(position) = item_position(&item) else {
            continue;
        };
        assert!(
            !seen.contains(&position),
            "duplicate transcript position {position:?}"
        );
        seen.push(position);
        if matches!(item, ReplayItem::TranscriptTurnEnd { .. }) {
            break;
        }
    }
    task.abort();
    let _ = task.await;
    drop(reader);
    drop(agent);
}

#[tokio::test]
async fn truncated_journal_at_record_boundary_reports_the_lost_tail() {
    truncated_tail_case(false).await;
}

#[tokio::test]
async fn truncated_journal_mid_record_reports_the_lost_tail() {
    truncated_tail_case(true).await;
}
