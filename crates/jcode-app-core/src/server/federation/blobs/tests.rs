use super::*;

#[cfg(unix)]
mod commits;

const SOURCE: DaemonId = DaemonId::from_bytes([0x11; 32]);
const TARGET: DaemonId = DaemonId::from_bytes([0x22; 32]);

#[test]
fn a_refusal_at_the_inbox_boundary_restores_staging_and_releases_registered_quota() {
    use super::super::{
        Link, Links,
        inbox::{Delivery, Inbox, Progress, Wakes},
    };
    use jcode_federation_types::{
        AttachedDirectMessage, Command, DirectMessage, MessageId, OpId, Operation, RefusalKind,
        Reply, SessionKey,
    };

    struct NoWake;
    impl Wakes for NoWake {
        fn session_exists(&self, _: &SessionKey) -> bool {
            true
        }
        fn wake(&self, _: &Delivery) -> Result<()> {
            panic!("refused command must never wake")
        }
        fn progress(&self, _: &Delivery) -> Result<Progress> {
            Ok(Progress::Missing)
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let store = BlobStore::open(temp.path()).unwrap();
    let links = temp.path().join("links");
    let from: SessionKey = "session_sender".parse().unwrap();
    let to: SessionKey = "session_receiver".parse().unwrap();
    Links::link(
        &links,
        Link {
            local: to.clone(),
            remote: from.clone(),
            daemon: SOURCE,
            address: "sender@mac".parse().unwrap(),
        },
    )
    .unwrap();
    let inbox = Inbox::open(temp.path().join("inbox"), links, NoWake).unwrap();
    let op = OpId::from_bytes([7; 16]);
    let registered = temp.path().join("registered");
    let previous = registered.join("session_receiver/previous");
    fs::create_dir_all(&previous).unwrap();
    File::create(previous.join("existing.bin"))
        .unwrap()
        .set_len(registered::BYTE_CEILING - 4096)
        .unwrap();
    let new_dir = registered
        .join(to.as_str())
        .join(MessageId::derive(SOURCE, op).as_str());
    let (permit, manifest) = offer(&store, b"blob");
    let offer = AttachmentOffer {
        name: "required.bin".into(),
        permit,
        manifest,
    };
    let mut stage = store.stage(SOURCE, permit, offer.manifest.clone()).unwrap();
    stage.accept(b"blob").unwrap();
    let registration = store
        .reserve_registration(std::slice::from_ref(&offer))
        .unwrap()
        .unwrap();
    let command = Command {
        op,
        body: Operation::AttachedDirectMessage(AttachedDirectMessage {
            message: DirectMessage {
                from,
                to,
                text: "never publish".into(),
                tldr: None,
                attempt: None,
            },
            attachments: vec![offer.clone()],
        }),
        pull_timeout_ms: None,
    };

    let published = || match fs::read_dir(&new_dir) {
        Ok(mut entries) => entries.next().is_some(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => panic!("cannot inspect registration: {error}"),
    };
    let reply = super::dm::commit_verified(
        &inbox,
        SOURCE,
        command,
        registration,
        vec![stage.verify().unwrap()],
        None,
        || published().then(super::attempt::expired),
    );
    assert!(
        matches!(reply, Reply::Refused(refusal) if refusal.kind == RefusalKind::AttachmentDeadlineExceeded)
    );
    assert!(
        matches!(inbox.receipt(SOURCE, op), Reply::Refused(refusal) if refusal.kind == RefusalKind::UnknownOp)
    );
    assert!(!published(), "late refusal left a permanent attachment");
    assert!(
        !new_dir.exists(),
        "late refusal left an empty publication directory"
    );
    assert!(
        store
            .reserve_registration(std::slice::from_ref(&offer))
            .unwrap()
            .is_some(),
        "refused object is still charged"
    );
    assert_eq!(
        store
            .stage(SOURCE, permit, offer.manifest)
            .unwrap()
            .prefix(),
        1
    );
}

#[tokio::test]
async fn admitted_pull_can_complete_after_the_permits_deadline() {
    let temp = tempfile::tempdir().unwrap();
    let store = BlobStore::open(temp.path()).unwrap();
    let bytes_per_second = 1024;
    let object = vec![0x5a; (bytes_per_second * RETENTION.as_secs()) as usize + CHUNK_BYTES];
    let (permit, manifest) = offer(&store, &object);
    let pull = Pull {
        permit,
        object: manifest.id().unwrap(),
        prefix: 0,
    };
    let permit_path = temp
        .path()
        .join("offers")
        .join(permit.to_string())
        .join("permit.json");
    let mut grant: TransferPermit =
        serde_json::from_slice(&fs::read(&permit_path).unwrap()).unwrap();
    let expired_at = unix_secs().unwrap() - 1;
    grant.expires_unix_secs = expired_at;
    crate::storage::write_text_secret(&permit_path, &serde_json::to_string(&grant).unwrap())
        .unwrap();

    // Open with a test clock. Disk reads then run after the real expiry, with
    // an object that needs more than RETENTION seconds at the chosen rate.
    let mut source = store
        .open_pull_at(TARGET, pull, expired_at - RETENTION.as_secs())
        .unwrap();
    let mut received = Vec::new();
    let mut buffer = vec![0; CHUNK_BYTES];
    while source.remaining_bytes() > 0 {
        let len = source.read_chunk(&mut buffer).await.unwrap();
        received.extend_from_slice(&buffer[..len]);
    }
    assert_eq!(received, object);
    drop(source);
    assert!(
        store.open_pull(TARGET, pull).is_err(),
        "an expired grant cannot open another pull"
    );
}

#[test]
fn completed_deliveries_do_not_consume_partial_staging_entries() {
    let temp = tempfile::tempdir().unwrap();
    let store = BlobStore::open(temp.path()).unwrap();
    let (_, manifest) = offer(&store, b"blob");
    for index in 0..=128u8 {
        let permit = PermitId::from_bytes([index; 16]);
        let mut partial = store.stage(SOURCE, permit, manifest.clone()).unwrap();
        partial.accept(b"blob").unwrap();
        let path = temp.path().join("registered").join(index.to_string());
        let registered = partial.verify().unwrap().register_file(&path).unwrap();
        assert_eq!(fs::read(registered.path()).unwrap(), b"blob");
        registered.complete().unwrap();
    }
}

fn offer(store: &BlobStore, data: &[u8]) -> (PermitId, Manifest) {
    store
        .offer(
            TARGET,
            ObjectKind::Attachment,
            "application/octet-stream".into(),
            data.len() as u64,
            data,
        )
        .unwrap()
}

#[test]
fn wrong_chunk_never_resolves_to_a_usable_file() {
    let temp = tempfile::tempdir().unwrap();
    let store = BlobStore::open(temp.path()).unwrap();
    let (permit, manifest) = offer(&store, b"confirmed data");
    let mut partial = store.stage(SOURCE, permit, manifest.clone()).unwrap();
    assert!(partial.accept(b"corrupted data").is_err());
    assert!(partial.verify().is_err());
    let mut retry = store.stage(SOURCE, permit, manifest).unwrap();
    assert_eq!(retry.prefix(), 0);
    retry.accept(b"confirmed data").unwrap();
    let verified = retry.verify().unwrap();
    let path = temp.path().join("registered").join("file");
    let registered = verified.register_file(&path).unwrap();
    assert_eq!(fs::read(registered.path()).unwrap(), b"confirmed data");
    registered.complete().unwrap();
}

#[tokio::test]
async fn equal_content_does_not_grant_access() {
    let temp = tempfile::tempdir().unwrap();
    let store = BlobStore::open(temp.path()).unwrap();
    let (permit, manifest) = offer(&store, b"same bytes");
    let (_, different_object) = store
        .offer(
            SOURCE,
            ObjectKind::Attachment,
            "text/plain".into(),
            10,
            &b"same bytes"[..],
        )
        .unwrap();
    assert_eq!(manifest.hash, different_object.hash);
    let pull = Pull {
        permit,
        object: manifest.id().unwrap(),
        prefix: 0,
    };
    assert!(store.open_pull(TARGET, pull).is_ok());
    assert!(store.open_pull(SOURCE, pull).is_err());
    assert!(
        store
            .open_pull(
                TARGET,
                Pull {
                    object: different_object.id().unwrap(),
                    ..pull
                }
            )
            .is_err()
    );
    assert!(
        store
            .open_pull(
                TARGET,
                Pull {
                    permit: PermitId::from_bytes([0; 16]),
                    ..pull
                }
            )
            .is_err()
    );
}

#[tokio::test]
async fn reopens_a_partial_and_only_sends_the_remainder() {
    let temp = tempfile::tempdir().unwrap();
    let store = BlobStore::open(temp.path()).unwrap();
    let mut original = vec![3u8; CHUNK_BYTES];
    original.extend_from_slice(b"tail");
    let (permit, manifest) = offer(&store, &original);
    let mut partial = store.stage(SOURCE, permit, manifest.clone()).unwrap();
    partial.accept(&original[..CHUNK_BYTES]).unwrap();
    drop(partial);
    drop(store);
    let store = BlobStore::open(temp.path()).unwrap();
    let object = manifest.id().unwrap();
    let mut partial = store.stage(SOURCE, permit, manifest).unwrap();
    let mut source = store
        .open_pull(
            TARGET,
            Pull {
                permit,
                object,
                prefix: partial.prefix(),
            },
        )
        .unwrap();
    let mut buffer = vec![0u8; CHUNK_BYTES];
    let sent = source.read_chunk(&mut buffer).await.unwrap();
    assert!(sent < original.len());
    assert_eq!(source.remaining_bytes(), 0);
    partial.accept(&buffer[..sent]).unwrap();
    assert_eq!(partial.verify().unwrap().read().unwrap(), original);
}
