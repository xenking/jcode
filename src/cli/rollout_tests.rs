use super::*;
use std::cell::RefCell;

const CLI_SHA: &str = "abcdef1234567890000000000000000000000000";
const DESKTOP_SHA: &str = "7654321fedcba000000000000000000000000000";

fn pair() -> Pair {
    Pair {
        cli: CLI_SHA.into(),
        desktop: DESKTOP_SHA.into(),
    }
}

struct Fake {
    _receipts: tempfile::TempDir,
    layout: Layout,
    arch: String,
    free: u64,
    reclaim_to: Option<u64>,
    refreshed_pair: Option<Pair>,
    admitted_pairs: Vec<Pair>,
    preparations_released: usize,
    built: bool,
    packaged: bool,
    mutations: RefCell<Vec<String>>,
    submitted: Option<(Pair, PathBuf, Option<PathBuf>, bool, Duration)>,
}

impl Fake {
    fn new() -> Self {
        let receipts = tempfile::tempdir().unwrap();
        acceptance::write_fixture(receipts.path(), &pair(), None);
        Self {
            layout: Layout {
                shaders: Shaders::Precompiled,
                jcode_repo: "/repos/jcode".into(),
                desktop_repo: "/repos/jcode-desktop".into(),
                jcode_worktree: "/wt/jcode".into(),
                desktop_worktree: "/wt/jcode-desktop".into(),
                cli_target_dir: "/cli-target".into(),
                desktop_target_dir: "/desktop-target".into(),
                dist_dir: "/dist".into(),
                app: "/fake/Applications/Jcode.app".into(),
                builds: "/home/builds".into(),
                acceptance_dir: receipts.path().to_owned(),
            },
            _receipts: receipts,
            arch: "arm64".into(),
            free: 100,
            reclaim_to: None,
            refreshed_pair: None,
            admitted_pairs: Vec::new(),
            preparations_released: 0,
            built: false,
            packaged: false,
            mutations: RefCell::new(Vec::new()),
            submitted: None,
        }
    }
}

impl Host for Fake {
    fn layout(&self) -> &Layout {
        &self.layout
    }
    fn arch(&self) -> String {
        self.arch.clone()
    }
    fn free_gb(&self) -> Result<u64> {
        Ok(self.free)
    }

    fn reclaim_disk(&mut self, minimum_gib: u64) -> Result<()> {
        assert_eq!(minimum_gib, MIN_FREE_GB);
        self.mutations.borrow_mut().push("reclaim".into());
        if let Some(free) = self.reclaim_to {
            self.free = free;
        }
        Ok(())
    }
    fn resolve(&mut self, repo: Repo, _reference: &str, fetch: bool) -> Result<String> {
        if fetch {
            self.mutations.borrow_mut().push("fetch".into());
            if let Some(pair) = &self.refreshed_pair {
                return Ok(match repo {
                    Repo::Jcode => pair.cli.clone(),
                    Repo::Desktop => pair.desktop.clone(),
                });
            }
        }
        Ok(match repo {
            Repo::Jcode => CLI_SHA,
            Repo::Desktop => DESKTOP_SHA,
        }
        .into())
    }

    fn admit(&mut self, pair: &Pair, _opts: &RolloutOptions) -> Result<Option<String>> {
        self.admitted_pairs.push(pair.clone());
        Ok(None)
    }

    fn release_preparation(&mut self) {
        self.preparations_released += 1;
    }
    fn commits_between(&self, _repo: Repo, _from: &str, _to: &str) -> Option<usize> {
        Some(2)
    }
    fn deployed(&self) -> Deployed {
        Deployed {
            cli_current: Some("123456789".into()),
            cli_shared: Some("123456789".into()),
            daemon_label: Some("123456789".into()),
            daemon_pid: Some(1234),
            ..Deployed::default()
        }
    }
    fn busy_sessions(&self) -> Result<Vec<String>> {
        Ok(vec!["session_otter_1".into()])
    }
    fn workers(&self) -> Result<Vec<(String, String)>> {
        Ok(vec![("session_otter_1".into(), "running".into())])
    }
    fn built_cli(&self, _pair: &Pair) -> Option<PathBuf> {
        self.built.then(|| "/target/jcode".into())
    }
    fn build_cli(&mut self, _pair: &Pair) -> Result<PathBuf> {
        self.mutations.borrow_mut().push("build".into());
        self.built = true;
        Ok("/target/jcode".into())
    }
    fn packaged_app(&self, _pair: &Pair) -> Option<PathBuf> {
        self.packaged.then(|| "/dist/Jcode.app".into())
    }
    fn package_desktop(&mut self, _pair: &Pair) -> Result<PathBuf> {
        self.mutations.borrow_mut().push("package".into());
        self.packaged = true;
        Ok("/dist/Jcode.app".into())
    }
    fn submit(
        &mut self,
        pair: &Pair,
        binary: &Path,
        app: Option<&Path>,
        options: &RolloutOptions,
    ) -> Result<String> {
        self.mutations.borrow_mut().push("submit".into());
        self.submitted = Some((
            pair.clone(),
            binary.to_path_buf(),
            app.map(Path::to_path_buf),
            options.now,
            options.drain_timeout,
        ));
        Ok("rollout_fixture".into())
    }
}

#[test]
fn prepare_only_builds_both_artifacts_without_submitting_a_reload() {
    let mut host = Fake::new();
    let opts = RolloutOptions {
        prepare_only: true,
        ..Default::default()
    };
    let mut out = Vec::new();
    assert_eq!(run(&mut host, &opts, &mut out).unwrap(), Outcome::Prepared);
    assert!(host.built && host.packaged && host.submitted.is_none());
    assert_eq!(host.preparations_released, 1);
    assert!(String::from_utf8(out).unwrap().contains("not installed"));
}

#[test]
fn paired_rollout_refuses_missing_blocked_and_wrong_pair_receipts_before_build() {
    let mut host = Fake::new();
    let dir = host.layout.acceptance_dir.clone();
    let receipt = acceptance::require(&host.layout, &pair()).unwrap();
    let dry_run = RolloutOptions {
        dry_run: true,
        ..RolloutOptions::default()
    };

    std::fs::remove_file(&receipt).unwrap();
    let err = run(&mut host, &dry_run, &mut Vec::new())
        .unwrap_err()
        .to_string();
    assert!(err.contains("rollout refused") && err.contains("scripts/accept-smoke.py"));
    assert!(err.contains(CLI_SHA) && err.contains(DESKTOP_SHA));
    assert!(host.mutations.borrow().is_empty());

    acceptance::write_fixture(&dir, &pair(), Some("ask_answer"));
    let err = run(&mut host, &RolloutOptions::default(), &mut Vec::new()).unwrap_err();
    assert!(format!("{err:#}").contains("required flow ask_answer did not pass"));
    assert_eq!(*host.mutations.borrow(), ["fetch", "fetch"]);
    assert!(host.submitted.is_none());

    let wrong = Pair {
        cli: DESKTOP_SHA.into(),
        desktop: CLI_SHA.into(),
    };
    let wrong_path = acceptance::write_fixture(&dir, &wrong, None);
    std::fs::copy(wrong_path, &receipt).unwrap();
    let err = run(&mut host, &dry_run, &mut Vec::new()).unwrap_err();
    assert!(format!("{err:#}").contains("SHA pair does not match"));

    acceptance::write_fixture(&dir, &pair(), None);
    assert_eq!(
        run(&mut host, &dry_run, &mut Vec::new()).unwrap(),
        Outcome::Planned
    );
}

#[test]
fn explicit_emergency_override_is_visible_without_a_receipt() {
    let mut host = Fake::new();
    std::fs::remove_file(acceptance::require(&host.layout, &pair()).unwrap()).unwrap();
    let opts = RolloutOptions {
        dry_run: true,
        skip_acceptance_smoke: true,
        ..RolloutOptions::default()
    };
    let mut out = Vec::new();
    assert_eq!(run(&mut host, &opts, &mut out).unwrap(), Outcome::Planned);
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("WARN") && text.contains("--skip-acceptance-smoke"));
    assert!(text.contains(CLI_SHA) && text.contains(DESKTOP_SHA));
    assert!(host.mutations.borrow().is_empty());
}

#[test]
fn dry_run_prints_every_phase_without_build_submit_or_host_mutations() {
    let mut host = Fake::new();
    let mut out = Vec::new();
    let outcome = run(
        &mut host,
        &RolloutOptions {
            dry_run: true,
            ..RolloutOptions::default()
        },
        &mut out,
    )
    .unwrap();
    assert_eq!(outcome, Outcome::Planned);
    assert!(host.mutations.borrow().is_empty());
    let text = String::from_utf8(out).unwrap();
    for phase in PHASES {
        assert!(text.contains(phase), "missing {phase}: {text}");
    }
    assert!(text.contains("atomic exchange"));
    assert!(text.contains("daemon journal"));
}

#[test]
fn dry_run_names_runtime_shaders_only_without_a_metal_toolchain() {
    let plan = |shaders| {
        let mut host = Fake::new();
        host.layout.shaders = shaders;
        let mut out = Vec::new();
        run(
            &mut host,
            &RolloutOptions {
                dry_run: true,
                ..RolloutOptions::default()
            },
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    };
    let runtime = plan(Shaders::Runtime);
    assert!(runtime.contains("runtime shaders"), "{runtime}");
    assert!(runtime.contains(Shaders::RUNTIME_FEATURE), "{runtime}");
    assert!(!plan(Shaders::Precompiled).contains("runtime shaders"));
}

#[test]
fn caller_only_prepares_artifacts_then_submits_durable_intent() {
    let mut host = Fake::new();
    let mut out = Vec::new();
    assert_eq!(
        run(&mut host, &RolloutOptions::default(), &mut out).unwrap(),
        Outcome::Submitted("rollout_fixture".into())
    );
    assert_eq!(
        *host.mutations.borrow(),
        ["fetch", "fetch", "build", "package", "submit"]
    );
    let (pair, binary, bundle, now, timeout) = host.submitted.unwrap();
    assert_eq!(pair.label(), "abcdef123");
    assert_eq!(binary, Path::new("/target/jcode"));
    assert_eq!(bundle.as_deref(), Some(Path::new("/dist/Jcode.app")));
    assert!(!now, "drain remains the default");
    assert_eq!(timeout, Duration::from_secs(900));
    assert!(String::from_utf8(out).unwrap().contains("caller may exit"));
}

#[test]
fn now_is_allowed_and_cli_does_not_wait_for_busy_workers() {
    let mut host = Fake::new();
    run(
        &mut host,
        &RolloutOptions {
            now: true,
            ..RolloutOptions::default()
        },
        &mut Vec::new(),
    )
    .unwrap();
    assert!(host.submitted.unwrap().3);
}

#[test]
fn no_desktop_submits_no_bundle_and_reuses_existing_binary() {
    let mut host = Fake::new();
    host.built = true;
    run(
        &mut host,
        &RolloutOptions {
            desktop: false,
            ..RolloutOptions::default()
        },
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(*host.mutations.borrow(), ["fetch", "fetch", "submit"]);
    assert!(host.submitted.unwrap().2.is_none());
}

#[test]
fn refuses_low_disk_after_one_reclaim_and_wrong_arch_before_any_mutation() {
    let mut host = Fake::new();
    host.free = 29;
    assert!(run(&mut host, &RolloutOptions::default(), &mut Vec::new()).is_err());
    assert_eq!(*host.mutations.borrow(), ["reclaim"]);
    host.mutations.borrow_mut().clear();
    host.free = 100;
    host.arch = "x86_64".into();
    assert!(run(&mut host, &RolloutOptions::default(), &mut Vec::new()).is_err());
    assert!(host.mutations.borrow().is_empty());
}

#[test]
fn low_disk_preview_is_read_only_and_real_rollout_can_proceed_after_reclaim() {
    let mut host = Fake::new();
    host.free = MIN_FREE_GB - 1;
    host.reclaim_to = Some(MIN_FREE_GB);
    let mut preview = Vec::new();
    run(
        &mut host,
        &RolloutOptions {
            dry_run: true,
            ..RolloutOptions::default()
        },
        &mut preview,
    )
    .unwrap();
    assert!(
        String::from_utf8(preview)
            .unwrap()
            .contains("would stop at plan")
    );
    assert!(host.mutations.borrow().is_empty());
    run(&mut host, &RolloutOptions::default(), &mut Vec::new()).unwrap();
    assert_eq!(host.mutations.borrow().first().unwrap(), "reclaim");
    assert!(host.submitted.is_some());
}

#[test]
fn recovered_rollout_requires_acceptance_and_admission_for_fetched_pair() {
    let fresh = Pair {
        cli: "1".repeat(40),
        desktop: "2".repeat(40),
    };
    for accepted in [false, true] {
        let mut host = Fake::new();
        host.free = MIN_FREE_GB - 1;
        host.reclaim_to = Some(MIN_FREE_GB);
        host.refreshed_pair = Some(fresh.clone());
        if accepted {
            acceptance::write_fixture(&host.layout.acceptance_dir, &fresh, None);
        }
        let result = run(&mut host, &RolloutOptions::default(), &mut Vec::new());
        assert_eq!(host.preparations_released, 1);
        assert_eq!(host.admitted_pairs[0], pair());
        assert_eq!(&host.mutations.borrow()[..3], ["reclaim", "fetch", "fetch"]);
        if accepted {
            result.unwrap();
            assert_eq!(host.admitted_pairs, [pair(), fresh.clone()]);
            assert_eq!(host.submitted.unwrap().0, fresh);
        } else {
            assert!(result.unwrap_err().to_string().contains("acceptance"));
            assert_eq!(host.admitted_pairs, [pair()]);
            assert!(host.submitted.is_none());
        }
    }
}

#[test]
fn parses_versions_and_labels() {
    assert_eq!(
        parse_desktop_version("Jcode Desktop v0.7.0 (e97162a)"),
        Some(("v0.7.0".into(), "e97162a".into()))
    );
    assert_eq!(
        parse_desktop_version("Jcode Desktop v0.7.0 (c949d89, dirty)"),
        Some(("v0.7.0".into(), "c949d89".into()))
    );
    assert_eq!(
        version_label_of(
            Path::new("/builds/versions/abcdef123/jcode"),
            Path::new("/builds")
        ),
        Some("abcdef123".into())
    );
    assert!(same_commit("abcdef123", "abcdef123456"));
    assert!(!same_commit("", "abcdef123"));
}
