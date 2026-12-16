use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
};

use anyhow::{Result, bail};
use jcode_federation_types::{
    Command, Cursor, DaemonId, DirectMessage, EventKind, EventOrder, OpId, Operation, RefusalKind,
    Reply, SessionKey,
};

use super::inbox::{Delivery, Inbox, Progress, Wakes};
use super::{Link, Links};

/// The session runtime as the inbox sees it: a durable wake queue keyed by
/// message ID and a transcript that records each turn's message ID.
#[derive(Default)]
struct Runtime {
    /// Message ID to turn input.
    queued: BTreeMap<String, String>,
    transcript: Vec<(String, String)>,
    /// Make the next `wake` fail, as a crash right after the commit would.
    crash_before_wake: bool,
}

#[derive(Clone, Default)]
struct FakeWakes(Arc<Mutex<Runtime>>);

impl FakeWakes {
    fn runtime(&self) -> std::sync::MutexGuard<'_, Runtime> {
        self.0.lock().unwrap()
    }

    /// What the deferred-wake queue does: one turn per queued ID whose input
    /// the transcript does not hold yet.
    fn run_turns(&self) {
        let mut runtime = self.runtime();
        for (id, input) in std::mem::take(&mut runtime.queued) {
            if runtime.transcript.iter().all(|(turn, _)| *turn != id) {
                runtime.transcript.push((id, input));
            }
        }
    }

    /// What a stop does: discard the session's queued wakes.
    fn stop_session(&self) {
        self.runtime().queued.clear();
    }

    fn turns(&self) -> usize {
        self.runtime().transcript.len()
    }
}

impl Wakes for FakeWakes {
    fn session_exists(&self, session: &SessionKey) -> bool {
        session.as_str() == "session_fox"
    }

    fn wake(&self, delivery: &Delivery) -> Result<()> {
        let mut runtime = self.runtime();
        if std::mem::take(&mut runtime.crash_before_wake) {
            bail!("daemon stopped before the wake was queued");
        }
        runtime
            .queued
            .insert(delivery.message.to_string(), delivery.input.message.clone());
        Ok(())
    }

    fn progress(&self, delivery: &Delivery) -> Result<Progress> {
        let runtime = self.runtime();
        let id = delivery.message.as_str();
        Ok(if runtime.queued.contains_key(id) {
            Progress::Queued
        } else if runtime.transcript.iter().any(|(turn, _)| turn == id) {
            Progress::Delivered
        } else {
            Progress::Missing
        })
    }
}

const OWL: DaemonId = DaemonId::from_bytes([1; 32]);
const STRANGER: DaemonId = DaemonId::from_bytes([2; 32]);

fn key(text: &str) -> SessionKey {
    text.parse().unwrap()
}

fn open(dir: &Path, wakes: &FakeWakes) -> Inbox<FakeWakes> {
    Inbox::open(dir.join("inbox"), dir.join("links"), wakes.clone()).unwrap()
}

fn linked_dir() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    Links::link(
        &temp.path().join("links"),
        Link {
            local: key("session_fox"),
            address: "owl@mac".parse().unwrap(),
            daemon: OWL,
            remote: key("session_owl"),
        },
    )
    .unwrap();
    temp
}

fn dm(op: u8, text: &str) -> Command {
    Command {
        op: OpId::from_bytes([op; 16]),
        body: Operation::DirectMessage(DirectMessage {
            from: key("session_owl"),
            to: key("session_fox"),
            text: text.into(),
            tldr: None,
        }),
        pull_timeout_ms: None,
    }
}

fn receipt(reply: Reply) -> jcode_federation_types::Receipt {
    match reply {
        Reply::Receipt(receipt) => receipt,
        other => panic!("expected a receipt, got {other:?}"),
    }
}

fn refusal(reply: Reply) -> RefusalKind {
    match reply {
        Reply::Refused(refusal) => refusal.kind,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[cfg(feature = "federation-blobs")]
fn limits(direct: bool) -> jcode_federation_types::blob::TransferLimits {
    jcode_federation_types::blob::TransferLimits {
        direct,
        relay_kib_per_sec: std::num::NonZeroU32::new(64).unwrap(),
    }
}

#[cfg(feature = "federation-blobs")]
fn attached_dm(store: &super::blobs::BlobStore, files: &[&[u8]]) -> Command {
    use jcode_federation_types::{AttachedDirectMessage, AttachmentOffer, blob::ObjectKind};
    let attachments = files
        .iter()
        .enumerate()
        .map(|(index, &bytes)| {
            let (permit, manifest) = store
                .offer(
                    OWL,
                    ObjectKind::Attachment,
                    "application/octet-stream".into(),
                    bytes.len() as u64,
                    bytes,
                )
                .unwrap();
            AttachmentOffer {
                name: format!("required-{index}.bin"),
                permit,
                manifest,
            }
        })
        .collect();
    let mut command = dm(1, "receive the entire attachment");
    let Operation::DirectMessage(message) = command.body else {
        panic!("expected a plain DM fixture")
    };
    command.body = Operation::AttachedDirectMessage(AttachedDirectMessage {
        message,
        attachments,
    });
    command
}

#[cfg(feature = "federation-blobs")]
#[tokio::test]
async fn relay_refuses_an_oversized_set_before_pulling() {
    let temp = linked_dir();
    let wakes = FakeWakes::default();
    let inbox = Arc::new(open(temp.path(), &wakes));
    let store = Arc::new(super::blobs::BlobStore::open(&temp.path().join("blobs")).unwrap());
    let chunk = vec![0; 96 * 1024];
    let command = attached_dm(&store, &[&chunk, &chunk]);
    let (attempt, _response) =
        super::blobs::AttachmentAttempt::open(std::time::Duration::from_secs(2));
    let reply = super::blobs::dm::receive(
        inbox.clone(),
        store,
        OWL,
        command.clone(),
        attempt,
        std::future::ready(Ok(limits(false))),
        |_| async { panic!("oversized relay DM opened a pull") },
    )
    .await;
    let Reply::Refused(refusal) = reply else {
        panic!("expected a relay refusal")
    };
    assert_eq!(refusal.kind, RefusalKind::AttachmentRelayLimit);
    assert!(
        refusal.detail.contains("196608")
            && refusal.detail.contains("direct path")
            && refusal.detail.contains("smaller extract")
    );
    assert_eq!(
        self::refusal(inbox.receipt(OWL, command.op)),
        RefusalKind::UnknownOp
    );
    wakes.run_turns();
    assert_eq!(wakes.turns(), 0);
}

#[cfg(feature = "federation-blobs")]
#[tokio::test]
async fn expired_pull_keeps_its_prefix_without_a_receipt_or_wake() {
    use jcode_federation_types::blob::CHUNK_BYTES;
    let temp = linked_dir();
    let wakes = FakeWakes::default();
    let inbox = Arc::new(open(temp.path(), &wakes));
    let store = Arc::new(super::blobs::BlobStore::open(&temp.path().join("blobs")).unwrap());
    let bytes = vec![1; CHUNK_BYTES + 1];
    let command = attached_dm(&store, &[&bytes]);
    let (attempt, _response) =
        super::blobs::AttachmentAttempt::open(std::time::Duration::from_millis(800));
    let reply = super::blobs::dm::receive(
        inbox.clone(),
        store.clone(),
        OWL,
        command.clone(),
        attempt,
        std::future::ready(Ok(limits(true))),
        |offer| {
            let store = store.clone();
            let bytes = &bytes;
            async move {
                let mut stage = store.stage(OWL, offer.permit, offer.manifest)?;
                stage.accept(&bytes[..CHUNK_BYTES])?;
                std::future::pending::<()>().await;
                stage.verify()
            }
        },
    )
    .await;
    assert_eq!(refusal(reply), RefusalKind::AttachmentDeadlineExceeded);
    assert_eq!(
        refusal(inbox.receipt(OWL, command.op)),
        RefusalKind::UnknownOp
    );
    wakes.run_turns();
    assert_eq!(wakes.turns(), 0);
    let Operation::AttachedDirectMessage(dm) = command.body else {
        panic!("expected attached DM")
    };
    let offer = &dm.attachments[0];
    let stage = store
        .stage(OWL, offer.permit, offer.manifest.clone())
        .unwrap();
    assert_eq!(stage.prefix(), 1);
}

#[cfg(feature = "federation-blobs")]
#[tokio::test]
async fn full_registered_quota_refuses_an_attachment_before_pulling() {
    use jcode_federation_types::{AttachedDirectMessage, AttachmentOffer, blob::ObjectKind};

    let temp = linked_dir();
    let wakes = FakeWakes::default();
    let inbox = Arc::new(open(temp.path(), &wakes));
    let root = temp.path().join("blobs");
    let stored = root.join("registered/session_fox/fdm_older");
    std::fs::create_dir_all(&stored).unwrap();
    std::fs::File::create(stored.join("older.bin"))
        .unwrap()
        .set_len(4 << 30)
        .unwrap();
    let store = Arc::new(super::blobs::BlobStore::open(&root).unwrap());
    let (permit, manifest) = store
        .offer(
            OWL,
            ObjectKind::Attachment,
            "application/octet-stream".into(),
            1,
            &b"x"[..],
        )
        .unwrap();
    let command = dm(1, "refuse before contacting the peer");
    let Operation::DirectMessage(message) = command.body else {
        panic!("expected a plain DM fixture")
    };
    let command = Command {
        op: command.op,
        body: Operation::AttachedDirectMessage(AttachedDirectMessage {
            message,
            attachments: vec![AttachmentOffer {
                name: "unpulled.bin".into(),
                permit,
                manifest,
            }],
        }),
        pull_timeout_ms: None,
    };
    let (attempt, _response) =
        super::blobs::AttachmentAttempt::open(std::time::Duration::from_secs(10));
    let reply = super::blobs::dm::receive(
        inbox.clone(),
        store,
        OWL,
        command.clone(),
        attempt,
        std::future::ready(Ok(limits(true))),
        |_| async { panic!("registered quota must be checked before pulling") },
    )
    .await;
    assert_eq!(refusal(reply), RefusalKind::AttachmentQuotaExceeded);
    assert_eq!(
        refusal(inbox.receipt(OWL, command.op)),
        RefusalKind::UnknownOp
    );
    wakes.run_turns();
    assert_eq!(wakes.turns(), 0);
}

#[cfg(feature = "federation-blobs")]
#[tokio::test]
async fn attachment_failure_leaves_no_receipt_or_model_input() {
    use jcode_federation_types::{AttachedDirectMessage, AttachmentOffer, blob::ObjectKind};

    let temp = linked_dir();
    let wakes = FakeWakes::default();
    let inbox = Arc::new(open(temp.path(), &wakes));
    let store = Arc::new(super::blobs::BlobStore::open(&temp.path().join("blobs")).unwrap());
    let bytes = b"verified attachment";
    let (permit, manifest) = store
        .offer(
            OWL,
            ObjectKind::Attachment,
            "application/octet-stream".into(),
            bytes.len() as u64,
            &bytes[..],
        )
        .unwrap();
    let command = dm(1, "must arrive with attachment");
    let Operation::DirectMessage(message) = command.body else {
        panic!("expected a plain DM fixture")
    };
    let command = Command {
        op: command.op,
        body: Operation::AttachedDirectMessage(AttachedDirectMessage {
            message,
            attachments: vec![AttachmentOffer {
                name: "required.txt".into(),
                permit,
                manifest,
            }],
        }),
        pull_timeout_ms: None,
    };
    let (attempt, _response) =
        super::blobs::AttachmentAttempt::open(std::time::Duration::from_secs(10));
    let unavailable = super::blobs::dm::receive(
        inbox.clone(),
        store.clone(),
        OWL,
        command.clone(),
        attempt,
        std::future::ready(Ok(limits(true))),
        |_| async { bail!("test peer refused attachment") },
    )
    .await;
    assert_eq!(refusal(unavailable), RefusalKind::Unavailable);
    assert_eq!(
        refusal(inbox.receipt(OWL, command.op)),
        RefusalKind::UnknownOp
    );
    wakes.run_turns();
    assert_eq!(
        wakes.turns(),
        0,
        "the recipient must not receive a text-only turn"
    );

    let (attempt, _retry_response) =
        super::blobs::AttachmentAttempt::open(std::time::Duration::from_secs(10));
    let accepted = super::blobs::dm::receive(
        inbox,
        store.clone(),
        OWL,
        command,
        attempt,
        std::future::ready(Ok(limits(true))),
        |offer| {
            let store = store.clone();
            async move {
                let mut staged = store.stage(OWL, offer.permit, offer.manifest)?;
                staged.accept(bytes)?;
                staged.verify()
            }
        },
    )
    .await;
    receipt(accepted);
    wakes.run_turns();
    let runtime = wakes.runtime();
    assert_eq!(runtime.transcript.len(), 1);
    let input = &runtime.transcript[0].1;
    let (_, file) = input
        .split_once("[Attached file: \"")
        .expect("local file reference");
    let (file, _) = file.split_once('"').expect("complete reference");
    assert!(Path::new(file).starts_with(temp.path()));
    assert_eq!(std::fs::read(file).unwrap(), bytes);
}

#[test]
fn a_repeated_op_returns_the_same_receipt_and_has_one_effect() {
    let temp = linked_dir();
    let wakes = FakeWakes::default();
    let inbox = open(temp.path(), &wakes);
    let first = receipt(inbox.command(OWL, dm(1, "hello fox")));
    assert_eq!(receipt(inbox.command(OWL, dm(1, "hello fox"))), first);
    wakes.run_turns();
    assert_eq!(receipt(inbox.command(OWL, dm(1, "hello fox"))), first);
    wakes.run_turns();
    assert_eq!(wakes.turns(), 1, "one message, one turn");
    assert_eq!(
        refusal(inbox.command(OWL, dm(1, "something else"))),
        RefusalKind::OpConflict
    );
    assert_eq!(
        receipt(inbox.receipt(OWL, first.op)),
        first,
        "a lost answer is recovered by GetReceipt with the same ID"
    );

    // The receipt is durable: a restarted daemon still answers the retry.
    drop(inbox);
    let inbox = open(temp.path(), &wakes);
    assert_eq!(receipt(inbox.command(OWL, dm(1, "hello fox"))), first);
    inbox.settle();
    wakes.run_turns();
    assert_eq!(wakes.turns(), 1);
}

#[test]
fn the_receipt_binds_the_operation_to_its_sender() {
    let temp = linked_dir();
    let wakes = FakeWakes::default();
    let inbox = open(temp.path(), &wakes);
    receipt(inbox.command(OWL, dm(1, "hello fox")));
    assert_eq!(
        refusal(inbox.command(STRANGER, dm(1, "hello fox"))),
        RefusalKind::NotVisible,
        "the same op from an unlinked daemon is a new, refused command"
    );
    assert_eq!(
        refusal(inbox.receipt(STRANGER, OpId::from_bytes([1; 16]))),
        RefusalKind::UnknownOp
    );
    let mut unknown_target = dm(2, "hi");
    let Operation::DirectMessage(message) = &mut unknown_target.body else {
        panic!("test message must not require attachments");
    };
    message.to = key("session_cat");
    assert_eq!(
        refusal(inbox.command(OWL, unknown_target)),
        RefusalKind::NotVisible
    );
    assert!(
        !temp
            .path()
            .join("inbox")
            .join(STRANGER.to_string())
            .exists(),
        "a refusal stores nothing"
    );
}

#[test]
fn a_restart_between_the_inbox_write_and_the_wake_gives_one_input_and_one_wake() {
    let temp = linked_dir();
    let wakes = FakeWakes::default();
    wakes.runtime().crash_before_wake = true;
    let inbox = open(temp.path(), &wakes);
    let accepted = receipt(inbox.command(OWL, dm(1, "hello fox")));
    wakes.run_turns();
    assert_eq!(wakes.turns(), 0, "the wake never got queued");

    // Restart: the record is the only trace, and recovery queues the wake.
    drop(inbox);
    let inbox = open(temp.path(), &wakes);
    assert_eq!(inbox.settle(), 1);
    wakes.run_turns();
    assert_eq!(inbox.settle(), 0, "delivered and retired");
    // A sender retry and further recovery passes change nothing.
    assert_eq!(receipt(inbox.command(OWL, dm(1, "hello fox"))), accepted);
    drop(inbox);
    let inbox = open(temp.path(), &wakes);
    assert_eq!(inbox.settle(), 0);
    wakes.run_turns();
    assert_eq!(wakes.turns(), 1);
}

#[test]
fn a_restart_after_the_wake_was_queued_does_not_queue_a_second_turn() {
    let temp = linked_dir();
    let wakes = FakeWakes::default();
    let inbox = open(temp.path(), &wakes);
    receipt(inbox.command(OWL, dm(1, "hello fox")));
    drop(inbox);
    let inbox = open(temp.path(), &wakes);
    assert_eq!(inbox.settle(), 1, "queued, not yet delivered");
    wakes.run_turns();
    // A turn whose input reached the transcript is never queued again, even
    // if the record was not retired before a crash.
    drop(inbox);
    let inbox = open(temp.path(), &wakes);
    assert_eq!(inbox.settle(), 0);
    wakes.run_turns();
    assert_eq!(wakes.turns(), 1);
}

#[test]
fn events_replay_after_a_cursor_and_land_in_order() {
    let temp = linked_dir();
    let wakes = FakeWakes::default();
    let inbox = open(temp.path(), &wakes);
    receipt(inbox.command(OWL, dm(1, "one")));
    receipt(inbox.command(OWL, dm(2, "two")));
    wakes.run_turns();
    inbox.settle();
    let (all, _) = inbox.events_after(OWL, Cursor(0));
    let cursors: Vec<u64> = all.iter().map(|event| event.cursor.0).collect();
    assert_eq!(cursors, [1, 2, 3, 4]);
    assert!(matches!(all[0].kind, EventKind::MessageAccepted { .. }));
    assert!(matches!(all[3].kind, EventKind::MessageDelivered { .. }));
    assert!(inbox.events_after(STRANGER, Cursor(0)).0.is_empty());

    // The sender sees them shuffled and duplicated, and applies each once.
    let mut order = EventOrder::after(Cursor(1));
    let mut applied = Vec::new();
    for event in [&all[3], &all[1], &all[0], &all[3], &all[2]] {
        applied.extend(order.accept(event.clone()));
    }
    assert_eq!(applied, all[1..]);

    // Cursors continue across a restart.
    drop(inbox);
    let inbox = open(temp.path(), &wakes);
    receipt(inbox.command(OWL, dm(3, "three")));
    let (after, _) = inbox.events_after(OWL, Cursor(4));
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].cursor, Cursor(5));
}

#[test]
fn the_recipient_reads_the_address_from_its_own_link() {
    let temp = linked_dir();
    let wakes = FakeWakes::default();
    let inbox = open(temp.path(), &wakes);
    receipt(inbox.command(OWL, dm(1, "hello fox")));
    wakes.run_turns();
    let (_, input) = wakes.runtime().transcript[0].clone();
    assert_eq!(input, "DM from owl@mac: hello fox");
}

#[test]
fn a_wake_cancelled_by_a_stop_is_dropped_not_queued_again() {
    let temp = linked_dir();
    let wakes = FakeWakes::default();
    let inbox = open(temp.path(), &wakes);
    receipt(inbox.command(OWL, dm(1, "hello fox")));
    wakes.stop_session();
    // The session was resumed, so no stop marker remains to explain the gap.
    assert_eq!(inbox.settle(), 0);
    drop(inbox);
    let inbox = open(temp.path(), &wakes);
    assert_eq!(inbox.settle(), 0);
    wakes.run_turns();
    assert_eq!(wakes.turns(), 0, "a stopped message never runs later");
    let (events, _) = inbox.events_after(OWL, Cursor(0));
    assert!(matches!(
        events.last().map(|event| &event.kind),
        Some(EventKind::MessageDropped { .. })
    ));
}

#[test]
fn the_boot_counter_grows_across_starts_and_refuses_to_restart_from_a_bad_file() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("boot");
    assert_eq!(super::next_boot(&path).unwrap(), 1);
    assert_eq!(super::next_boot(&path).unwrap(), 2);

    // A counter that fell back to 1 would let a peer mistake this start for
    // the first one.
    std::fs::write(&path, "not a number").unwrap();
    assert!(super::next_boot(&path).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "not a number");
}
