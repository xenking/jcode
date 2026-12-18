use std::{
    cell::Cell,
    io::Write as _,
    num::NonZeroU32,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command as Git, Stdio},
    sync::Mutex,
    time::{Duration, SystemTime},
};

use jcode_federation_types::{
    AttachedDirectMessage, Command, DirectMessage, GitOid, MessageId, OpId, Operation, RefusalKind,
    Reply, SessionKey,
    blob::{CommitRange, GIT_PACK_MEDIA_TYPE, TransferLimits},
};

use super::super::super::{
    Link, Links,
    blobs::commits as transfer,
    budget::Budget,
    inbox::{Delivery, Inbox, Progress, Wakes},
    register_bound_session,
    request::Outbox,
};
use super::*;

struct WakesTo {
    cwd: PathBuf,
    deliveries: Arc<Mutex<Vec<Delivery>>>,
}

impl Wakes for WakesTo {
    fn session_exists(&self, _: &SessionKey) -> bool {
        true
    }

    fn working_dir(&self, _: &SessionKey) -> Result<PathBuf> {
        Ok(self.cwd.clone())
    }

    fn wake(&self, delivery: &Delivery) -> Result<()> {
        self.deliveries.lock().unwrap().push(delivery.clone());
        Ok(())
    }

    fn progress(&self, _: &Delivery) -> Result<Progress> {
        Ok(Progress::Queued)
    }
}

struct Pair {
    root: tempfile::TempDir,
    sender: PathBuf,
    receiver: PathBuf,
    store: Arc<BlobStore>,
    inbox: Arc<Inbox<WakesTo>>,
    delivered: Arc<Mutex<Vec<Delivery>>>,
    range: CommitRange,
}

impl Pair {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let sender = root.path().join("sender");
        let receiver = root.path().join("receiver");
        git(
            root.path(),
            &["init", "--initial-branch=main", sender.to_str().unwrap()],
        );
        fs::write(sender.join("tracked"), "base\n").unwrap();
        git(&sender, &["add", "tracked"]);
        git(&sender, &["commit", "-m", "base"]);
        git(
            root.path(),
            &[
                "clone",
                "--local",
                sender.to_str().unwrap(),
                receiver.to_str().unwrap(),
            ],
        );
        fs::write(sender.join("shared"), "new file\n").unwrap();
        git(&sender, &["add", "shared"]);
        git(&sender, &["commit", "-m", "head"]);
        let range = transfer::resolve(&sender, "main", Some("main~1")).unwrap();
        let store = Arc::new(BlobStore::open(&root.path().join("blobs")).unwrap());
        let links = root.path().join("links");
        Links::link(
            &links,
            Link {
                local: "session_receiver".parse().unwrap(),
                remote: "session_sender".parse().unwrap(),
                daemon: SOURCE,
                address: "sender@mac".parse().unwrap(),
            },
        )
        .unwrap();
        let delivered = Arc::new(Mutex::new(Vec::new()));
        let inbox = Arc::new(
            Inbox::open(
                root.path().join("inbox"),
                links,
                WakesTo {
                    cwd: receiver.clone(),
                    deliveries: delivered.clone(),
                },
            )
            .unwrap(),
        );
        Self {
            root,
            sender,
            receiver,
            store,
            inbox,
            delivered,
            range,
        }
    }

    fn offer(&self, range: CommitRange) -> AttachmentOffer {
        transfer::offer(&self.store, TARGET, &self.sender, range).unwrap()
    }

    fn raw_offer(&self, pack: &[u8]) -> AttachmentOffer {
        let (permit, manifest) = self
            .store
            .offer(
                TARGET,
                ObjectKind::GitPack(self.range),
                GIT_PACK_MEDIA_TYPE.into(),
                pack.len() as u64,
                pack,
            )
            .unwrap();
        AttachmentOffer {
            name: "commits".into(),
            permit,
            manifest,
        }
    }

    async fn receive_on(
        &self,
        inbox: &Arc<Inbox<WakesTo>>,
        command: Command,
        allow_pull: bool,
    ) -> Reply {
        let (attempt, _response) = AttachmentAttempt::open(Duration::from_secs(30));
        dm::receive(
            inbox.clone(),
            self.store.clone(),
            SOURCE,
            command,
            attempt,
            async {
                Ok(TransferLimits {
                    direct: true,
                    relay_kib_per_sec: NonZeroU32::new(64).unwrap(),
                })
            },
            |offer| async move {
                assert!(
                    allow_pull,
                    "receiver must not pull a refused or replayed operation"
                );
                self.pull(offer).await
            },
        )
        .await
    }

    async fn receive(&self, command: Command, allow_pull: bool) -> Reply {
        self.receive_on(&self.inbox, command, allow_pull).await
    }

    async fn pull(&self, offer: AttachmentOffer) -> Result<VerifiedBlob> {
        let object = offer.manifest.id()?;
        let mut partial = self.store.stage(SOURCE, offer.permit, offer.manifest)?;
        let mut source = self.store.open_pull(
            TARGET,
            Pull {
                permit: offer.permit,
                object,
                prefix: partial.prefix(),
            },
        )?;
        let mut chunk = vec![0; CHUNK_BYTES];
        while source.remaining_bytes() > 0 {
            let len = source.read_chunk(&mut chunk).await?;
            partial.accept(&chunk[..len])?;
        }
        partial.verify()
    }

    fn no_import(&self, op: u8, before: &[u8]) {
        assert_eq!(objects(&self.receiver), before);
        assert!(review_refs(&self.receiver).is_empty());
        assert!(self.delivered.lock().unwrap().is_empty());
        refused(
            self.inbox.receipt(SOURCE, op_id(op)),
            RefusalKind::UnknownOp,
        );
    }
}

fn git_cmd(cwd: &Path) -> Git {
    let mut git = Git::new("git");
    for (key, _) in jcode_env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            git.env_remove(key);
        }
    }
    git.current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgSign=false",
        ]);
    git
}

fn git(cwd: &Path, args: &[&str]) -> Vec<u8> {
    let out = git_cmd(cwd).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn op_id(op: u8) -> OpId {
    OpId::from_bytes([op; 16])
}

fn command(op: u8, offer: AttachmentOffer) -> Command {
    Command {
        op: op_id(op),
        pull_timeout_ms: None,
        body: Operation::AttachedDirectMessage(AttachedDirectMessage {
            message: DirectMessage {
                from: "session_sender".parse().unwrap(),
                to: "session_receiver".parse().unwrap(),
                text: "please review".into(),
                tldr: None,
                attempt: None,
            },
            attachments: vec![offer],
        }),
    }
}

fn review_name(op: u8) -> String {
    format!(
        "refs/jcode/review/{}",
        MessageId::derive(SOURCE, op_id(op)).as_str()
    )
}

fn review_refs(repo: &Path) -> Vec<u8> {
    git(repo, &["for-each-ref", "refs/jcode/review/"])
}

fn objects(repo: &Path) -> Vec<u8> {
    let output = git(
        repo,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    );
    let mut oids: Vec<_> = output.split(|&byte| byte == b'\n').collect();
    oids.sort_unstable();
    oids.dedup();
    oids.join(&b'\n')
}

fn refused(reply: Reply, expected: RefusalKind) -> String {
    let Reply::Refused(refusal) = reply else {
        panic!("expected refusal, got {reply:?}")
    };
    assert_eq!(refusal.kind, expected, "{refusal:?}");
    refusal.detail
}

fn pack(repo: &Path, revisions: &[GitOid], walk: bool) -> Vec<u8> {
    let mut git = git_cmd(repo);
    git.args(["pack-objects", "--stdout"]);
    if walk {
        git.arg("--revs");
    }
    let mut child = git
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    for oid in revisions {
        writeln!(child.stdin.as_mut().unwrap(), "{oid}").unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    out.stdout
}

fn budget_bound(pair: &Pair) -> (Arc<Inbox<WakesTo>>, Arc<Budget>, rusqlite::Connection) {
    register_bound_session(pair.root.path(), "session_receiver");
    let db =
        rusqlite::Connection::open(pair.root.path().join("federation/budgets.sqlite3")).unwrap();
    db.execute(
        "UPDATE bindings SET root=?1 WHERE session='session_receiver'",
        [SOURCE.to_string()],
    )
    .unwrap();
    let (outbox, _outgoing) = Outbox::channel();
    let budget = Arc::new(Budget::start(pair.root.path(), outbox).unwrap());
    let inbox = Arc::new(
        Inbox::open(
            pair.root.path().join("inbox"),
            pair.root.path().join("links"),
            WakesTo {
                cwd: pair.receiver.clone(),
                deliveries: pair.delivered.clone(),
            },
        )
        .unwrap()
        .with_budget(budget.clone()),
    );
    (inbox, budget, db)
}

fn grant_credit(
    inbox: &Inbox<WakesTo>,
    budget: &Budget,
    db: &rusqlite::Connection,
    op: OpId,
) -> Reply {
    use jcode_federation_types::budget::{BudgetOperation, Credit, CreditId, Envelope, SeatId};
    let seat: String = db
        .query_row(
            "SELECT seat FROM bindings WHERE session='session_receiver'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let action = BudgetOperation::Credit {
        credit: Credit {
            id: CreditId(op),
            seat: SeatId(seat.parse().unwrap()),
            amount: Envelope {
                requests: 1,
                tool_calls: 1,
                ..Envelope::ZERO
            },
        },
        request: None,
    };
    inbox.apply_budget(SOURCE, op, || {
        budget.command(
            SOURCE,
            Command {
                op,
                body: Operation::Budget(action.clone()),
                pull_timeout_ms: None,
            },
            action,
        )
    })
}

fn budget_totals(db: &rusqlite::Connection) -> (String, String, u64) {
    db.query_row(
        "SELECT amount, usage, (SELECT COUNT(*) FROM debits) FROM credits",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

#[tokio::test]
async fn repeated_op_with_another_commit_range_is_op_conflict_without_a_second_import() {
    let pair = Pair::new();
    let original = command(1, pair.offer(pair.range));
    fs::write(pair.sender.join("second"), "another result\n").unwrap();
    git(&pair.sender, &["add", "second"]);
    git(&pair.sender, &["commit", "-m", "another"]);
    let other_range = transfer::resolve(&pair.sender, "HEAD", Some("HEAD~1")).unwrap();
    let changed = command(1, pair.offer(other_range));
    assert_ne!(
        original.body.digest().unwrap(),
        changed.body.digest().unwrap()
    );
    let mut altered = pack(&pair.sender, &[pair.range.head], true);
    *altered.last_mut().unwrap() ^= 0x01;
    let altered = command(1, pair.raw_offer(&altered));
    assert_ne!(
        original.body.digest().unwrap(),
        altered.body.digest().unwrap()
    );

    let first = pair.receive(original.clone(), true).await;
    assert!(matches!(first, Reply::Receipt(_)), "{first:?}");
    let before_objects = objects(&pair.receiver);
    let before_refs = review_refs(&pair.receiver);
    let reopened = Arc::new(
        Inbox::open(
            pair.root.path().join("inbox"),
            pair.root.path().join("links"),
            WakesTo {
                cwd: pair.receiver.clone(),
                deliveries: pair.delivered.clone(),
            },
        )
        .unwrap(),
    );
    let conflict = pair.receive_on(&reopened, changed, false).await;
    assert_eq!(
        refused(conflict, RefusalKind::OpConflict),
        "this operation ID was used with a different payload"
    );
    assert_eq!(pair.receive_on(&reopened, original, false).await, first);
    assert_eq!(objects(&pair.receiver), before_objects);
    assert_eq!(review_refs(&pair.receiver), before_refs);
    assert_eq!(
        git(&pair.receiver, &["rev-parse", &review_name(1)]),
        format!("{}\n", pair.range.head).into_bytes()
    );
    assert_eq!(pair.delivered.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn commit_range_to_a_budget_bound_seat_is_free_and_needs_no_credit() {
    let pair = Pair::new();
    let (inbox, budget, db) = budget_bound(&pair);
    let credit = grant_credit(&inbox, &budget, &db, op_id(2));
    assert!(matches!(credit, Reply::BudgetReceipt(_)), "{credit:?}");
    let before = budget_totals(&db);
    let command = command(1, pair.offer(pair.range));
    let reply = pair.receive_on(&inbox, command, true).await;
    assert!(matches!(reply, Reply::Receipt(_)), "{reply:?}");
    assert_eq!(
        git(&pair.receiver, &["rev-parse", &review_name(1)]),
        format!("{}\n", pair.range.head).into_bytes()
    );
    let delivered = pair.delivered.lock().unwrap();
    assert_eq!(delivered.len(), 1);
    assert!(delivered[0].input.message.ends_with(&format!(
        "[Attached commits: {}, head {}, base {}, 1 commits]",
        review_name(1),
        pair.range.head,
        pair.range.base.unwrap()
    )));
    assert_eq!(budget_totals(&db), before);
    assert!(budget.receipt(SOURCE, op_id(1)).unwrap().is_none());
}

#[tokio::test]
async fn budget_bound_commit_refusal_before_inbox_write_leaves_no_ref_or_charge() {
    let pair = Pair::new();
    let (inbox, budget, db) = budget_bound(&pair);
    let credit = grant_credit(&inbox, &budget, &db, op_id(2));
    assert!(matches!(credit, Reply::BudgetReceipt(_)), "{credit:?}");
    let before_totals = budget_totals(&db);
    let offer = pair.offer(pair.range);
    let stage = pair.pull(offer.clone()).await.unwrap();
    let registration = pair
        .store
        .reserve_registration(std::slice::from_ref(&offer))
        .unwrap()
        .unwrap();
    let before = objects(&pair.receiver);
    let checks = Cell::new(0);
    let result = dm::commit_verified(
        &inbox,
        SOURCE,
        command(1, offer.clone()),
        registration,
        vec![stage],
        Some(transfer::ImportTarget::open(&pair.receiver, pair.range).unwrap()),
        || {
            let count = checks.replace(checks.get() + 1);
            (count > 0).then(attempt::expired)
        },
    );
    refused(result, RefusalKind::AttachmentDeadlineExceeded);
    pair.no_import(1, &before);
    refused(inbox.receipt(SOURCE, op_id(1)), RefusalKind::UnknownOp);
    assert_eq!(budget_totals(&db), before_totals);
    let used = pair
        .root
        .path()
        .join("blobs/registered/session_receiver/previous");
    fs::create_dir_all(&used).unwrap();
    File::create(used.join("existing.bin"))
        .unwrap()
        .set_len(registered::BYTE_CEILING - 4096)
        .unwrap();
    assert!(pair.store.reserve_registration(&[offer]).unwrap().is_some());
}

#[tokio::test]
async fn publishes_only_review_refs_and_replays_one_receipt() {
    let pair = Pair::new();
    let dest = &pair.receiver;
    let src = &pair.sender;
    fs::write(
        src.join(".gitmodules"),
        "[submodule \"foreign\"]\n\tpath = foreign\n\turl = file:///no-such-remote\n",
    )
    .unwrap();
    git(src, &["add", ".gitmodules"]);
    git(
        src,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000,4242424242424242424242424242424242424242,foreign",
        ],
    );
    git(src, &["commit", "-m", "record foreign gitlink"]);
    let range = transfer::resolve(src, "HEAD", Some("HEAD~2")).unwrap();
    fs::write(dest.join("tracked"), "staged\n").unwrap();
    git(dest, &["add", "tracked"]);
    fs::write(dest.join("tracked"), "unstaged\n").unwrap();
    fs::write(dest.join("untracked"), "untracked\n").unwrap();
    let head = git(dest, &["rev-parse", "HEAD"]);
    let index = fs::read(dest.join(".git/index")).unwrap();
    let status = git(dest, &["--no-optional-locks", "status", "--porcelain"]);
    let old_refs = git(
        dest,
        &["for-each-ref", "refs/heads", "refs/remotes", "refs/tags"],
    );
    let hook = dest.join(".git/hooks/reference-transaction");
    fs::write(&hook, "#!/bin/sh\nprintf ran > hook-ran\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    let offer = pair.offer(range);
    assert!(
        !String::from_utf8(objects(dest))
            .unwrap()
            .contains(&range.head.to_string())
    );

    let cmd = command(1, offer.clone());
    let receipt = pair.receive(cmd.clone(), true).await;
    assert!(matches!(receipt, Reply::Receipt(_)), "{receipt:?}");
    let after = objects(dest);
    let pack_count = git(dest, &["count-objects", "-v"]);
    assert_eq!(pair.receive(cmd, false).await, receipt);
    let full = pair.offer(CommitRange {
        base: None,
        ..range
    });
    assert_ne!(full.manifest.hash, offer.manifest.hash);
    assert!(matches!(
        pair.receive(command(2, full), true).await,
        Reply::Receipt(_)
    ));
    assert_eq!(objects(dest), after);
    assert_eq!(git(dest, &["count-objects", "-v"]), pack_count);
    assert_eq!(git(dest, &["rev-parse", "HEAD"]), head);
    assert_eq!(fs::read(dest.join(".git/index")).unwrap(), index);
    assert_eq!(
        git(dest, &["--no-optional-locks", "status", "--porcelain"]),
        status
    );
    assert_eq!(
        git(
            dest,
            &["for-each-ref", "refs/heads", "refs/remotes", "refs/tags"]
        ),
        old_refs
    );
    assert_eq!(fs::read(dest.join("tracked")).unwrap(), b"unstaged\n");
    assert_eq!(fs::read(dest.join("untracked")).unwrap(), b"untracked\n");
    assert!(!dest.join("foreign").exists());
    assert!(!dest.join("hook-ran").exists());
    assert!(!dest.join(".git/hook-ran").exists());
    let delivered = pair.delivered.lock().unwrap();
    assert_eq!(delivered.len(), 2);
    for (op, delivery) in (1..=2).zip(delivered.iter()) {
        let reference = review_name(op);
        assert_eq!(
            git(dest, &["rev-parse", &reference]),
            format!("{}\n", range.head).into_bytes()
        );
        let (base, count) = if op == 1 {
            (range.base.unwrap().to_string(), 2)
        } else {
            ("none".into(), 3)
        };
        assert!(delivery.input.message.ends_with(&format!(
            "[Attached commits: {reference}, head {}, base {base}, {count} commits]",
            range.head
        )));
    }
}

#[tokio::test]
async fn full_closure_needs_no_base() {
    let pair = Pair::new();
    git(
        &pair.receiver,
        &["commit", "--allow-empty", "-m", "unrelated local work"],
    );
    let range = CommitRange {
        base: None,
        ..pair.range
    };
    assert!(matches!(
        pair.receive(command(1, pair.offer(range)), true).await,
        Reply::Receipt(_)
    ));
    assert!(
        pair.delivered.lock().unwrap()[0]
            .input
            .message
            .ends_with(", base none, 2 commits]")
    );
    assert_eq!(
        git(
            &pair.receiver,
            &["show", &format!("{}:shared", review_name(1))]
        ),
        b"new file\n"
    );
}

#[tokio::test]
async fn invalid_and_incomplete_packs_publish_no_objects() {
    let pair = Pair::new();
    let before = objects(&pair.receiver);
    let mut corrupted = pack(&pair.sender, &[pair.range.head], true);
    *corrupted.last_mut().unwrap() ^= 0x01;
    for (op, bytes) in [
        (1, corrupted),
        (2, pack(&pair.sender, &[pair.range.head], false)),
    ] {
        let detail = refused(
            pair.receive(command(op, pair.raw_offer(&bytes)), true)
                .await,
            RefusalKind::Unavailable,
        );
        assert!(detail.contains("verification"), "{detail}");
        pair.no_import(op, &before);
    }
    let before_refs = git(&pair.receiver, &["for-each-ref"]);
    git(
        &pair.receiver,
        &[
            "fetch",
            "--no-tags",
            pair.sender.to_str().unwrap(),
            &pair.range.head.to_string(),
        ],
    );
    let oid = String::from_utf8(git(&pair.receiver, &["rev-parse", "HEAD:tracked"])).unwrap();
    let (prefix, suffix) = oid.trim().split_at(2);
    // Keep the base commit and its tree but remove a blob indirectly reached by the new head.
    fs::remove_file(pair.receiver.join(".git/objects").join(prefix).join(suffix)).unwrap();
    let before = objects(&pair.receiver);
    let empty_pack = pack(&pair.sender, &[], false);
    let detail = refused(
        pair.receive(command(3, pair.raw_offer(&empty_pack)), true)
            .await,
        RefusalKind::Unavailable,
    );
    assert!(detail.contains("incomplete object closure"), "{detail}");
    pair.no_import(3, &before);
    assert_eq!(git(&pair.receiver, &["for-each-ref"]), before_refs);
}

#[tokio::test]
async fn missing_base_no_repo_and_alternates_refuse_before_pull() {
    let pair = Pair::new();
    let offer = pair.offer(pair.range);
    let ObjectKind::GitPack(mut range) = offer.manifest.kind else {
        unreachable!()
    };
    let absent = "ef".repeat(20);
    range.base = Some(absent.parse().unwrap());
    let mut bad_offer = offer.clone();
    bad_offer.manifest.kind = ObjectKind::GitPack(range);
    let before = objects(&pair.receiver);
    let detail = refused(
        pair.receive(command(1, bad_offer), false).await,
        RefusalKind::Unavailable,
    );
    assert!(detail.contains(&absent));
    pair.no_import(1, &before);

    let alternate = pair.receiver.join(".git/objects/info/alternates");
    fs::write(
        &alternate,
        pair.sender.join(".git/objects").to_str().unwrap(),
    )
    .unwrap();
    let detail = refused(
        pair.receive(command(2, offer.clone()), false).await,
        RefusalKind::Unavailable,
    );
    assert!(detail.contains("alternates file"));
    fs::rename(alternate, pair.receiver.join(".git/alternates-not-used")).unwrap();
    pair.no_import(2, &before);
    fs::rename(
        pair.receiver.join(".git"),
        pair.receiver.join("disabled-git"),
    )
    .unwrap();
    let detail = refused(
        pair.receive(command(3, offer), false).await,
        RefusalKind::Unavailable,
    );
    assert!(detail.contains("not in a Git repository"));
}

#[tokio::test]
async fn preexisting_review_ref_cannot_be_repointed_or_dereferenced() {
    let pair = Pair::new();
    let dest = &pair.receiver;
    let base = pair.range.base.unwrap();
    git(dest, &["update-ref", &review_name(1), &base.to_string()]);
    git(dest, &["symbolic-ref", &review_name(2), "refs/heads/main"]);
    let before_refs = git(dest, &["for-each-ref"]);
    let before_objects = objects(dest);
    let offer = pair.offer(pair.range);
    for op in 1..=2 {
        refused(
            pair.receive(command(op, offer.clone()), true).await,
            RefusalKind::Unavailable,
        );
        assert_eq!(git(dest, &["for-each-ref"]), before_refs);
        assert_eq!(objects(dest), before_objects);
    }
    git(dest, &["symbolic-ref", "HEAD", &review_name(3)]);
    refused(
        pair.receive(command(3, offer), true).await,
        RefusalKind::Unavailable,
    );
    assert_eq!(
        git(dest, &["symbolic-ref", "HEAD"]),
        format!("{}\n", review_name(3)).into_bytes()
    );
    assert_eq!(git(dest, &["for-each-ref"]), before_refs);
}

#[tokio::test]
async fn late_inbox_refusal_leaves_no_ref_or_charge() {
    let pair = Pair::new();
    let offer = pair.offer(pair.range);
    let stage = pair.pull(offer.clone()).await.unwrap();
    let registration = pair
        .store
        .reserve_registration(std::slice::from_ref(&offer))
        .unwrap()
        .unwrap();
    let before = objects(&pair.receiver);
    let checks = Cell::new(0);
    let result = dm::commit_verified(
        &pair.inbox,
        SOURCE,
        command(1, offer.clone()),
        registration,
        vec![stage],
        Some(transfer::ImportTarget::open(&pair.receiver, pair.range).unwrap()),
        || {
            let count = checks.replace(checks.get() + 1);
            (count > 0).then(attempt::expired)
        },
    );
    refused(result, RefusalKind::AttachmentDeadlineExceeded);
    pair.no_import(1, &before);
    let used = pair
        .root
        .path()
        .join("blobs/registered/session_receiver/previous");
    fs::create_dir_all(&used).unwrap();
    File::create(used.join("existing.bin"))
        .unwrap()
        .set_len(registered::BYTE_CEILING - 4096)
        .unwrap();
    assert!(pair.store.reserve_registration(&[offer]).unwrap().is_some());
}

#[tokio::test]
async fn imported_git_storage_counts_against_quota_after_reopen() {
    let mut pair = Pair::new();
    let root = pair.root.path().join("blobs");
    File::create(root.join("registered/existing.bin"))
        .unwrap()
        .set_len(registered::BYTE_CEILING - 4096)
        .unwrap();
    let offer = pair.offer(pair.range);
    assert!(matches!(
        pair.receive(command(1, offer), true).await,
        Reply::Receipt(_)
    ));
    pair.store = Arc::new(BlobStore::open(&root).unwrap());
    git(
        &pair.sender,
        &["commit", "--allow-empty", "-m", "more Git data"],
    );
    let next = transfer::resolve(&pair.sender, "HEAD", Some("HEAD~1")).unwrap();
    let offer = pair.offer(next);
    refused(
        pair.receive(command(2, offer), false).await,
        RefusalKind::AttachmentQuotaExceeded,
    );
    assert_eq!(
        git(
            &pair.receiver,
            &["for-each-ref", "--format=%(refname)", "refs/jcode/review/"]
        ),
        format!("{}\n", review_name(1)).into_bytes()
    );
    assert!(
        !String::from_utf8(objects(&pair.receiver))
            .unwrap()
            .contains(&next.head.to_string())
    );
}

#[tokio::test]
async fn pack_index_bytes_cannot_exceed_the_registered_ceiling() {
    let pair = Pair::new();
    let bytes: Vec<u8> = (0..512_u64)
        .flat_map(|seed| *blake3::hash(&seed.to_le_bytes()).as_bytes())
        .collect();
    fs::write(pair.sender.join("payload"), bytes).unwrap();
    git(&pair.sender, &["add", "payload"]);
    git(&pair.sender, &["commit", "-m", "large pack"]);
    let range = transfer::resolve(&pair.sender, "HEAD", Some("HEAD~2")).unwrap();
    let offer = pair.offer(range);
    assert!(offer.manifest.bytes > 4096);
    let existing = pair.root.path().join("blobs/registered/existing.bin");
    File::create(existing)
        .unwrap()
        .set_len(registered::BYTE_CEILING - offer.manifest.bytes)
        .unwrap();
    let before = objects(&pair.receiver);
    let detail = refused(
        pair.receive(command(1, offer), true).await,
        RefusalKind::AttachmentQuotaExceeded,
    );
    assert!(detail.contains("Git pack and index"));
    pair.no_import(1, &before);
}

#[tokio::test]
async fn stale_quarantine_is_reaped_and_a_fresh_one_stays() {
    let pair = Pair::new();
    let objects_dir = pair.receiver.join(".git/objects");
    let stale = objects_dir.join("jcode-import-stale");
    let fresh = objects_dir.join("jcode-import-fresh");
    for dir in [&stale, &fresh] {
        fs::create_dir_all(dir.join("pack")).unwrap();
    }
    let old = SystemTime::now() - Duration::from_secs(60 * 60);
    File::open(&stale).unwrap().set_modified(old).unwrap();
    assert!(matches!(
        pair.receive(command(1, pair.offer(pair.range)), true).await,
        Reply::Receipt(_)
    ));
    assert!(!stale.exists(), "stale quarantine must be reaped");
    assert!(
        fresh.exists(),
        "fresh quarantine may belong to a running import"
    );
}
