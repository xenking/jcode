//! A real home directory with a real Git checkout, outside every temporary
//! root, so the gate sees on disk what a user's machine has.

use jcode_command_risk::{GateOutcome, Justification, RiskContext, assess, gate};
use std::path::PathBuf;

pub struct Fixture {
    _root: tempfile::TempDir,
    home: PathBuf,
    ctx: RiskContext,
}

impl Fixture {
    pub fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("rebinding")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .unwrap();
        let home = root.path().join("home");
        let repo = home.join("proj");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(home.join("notes")).unwrap();
        let ctx = RiskContext {
            working_dir: Some(repo),
            home_dir: Some(home.clone()),
            scratch_dir: Some("/tmp/rebinding-fixture/scratch".into()),
            temp_dir: Some("/tmp/rebinding-fixture/temp".into()),
            ..Default::default()
        };
        Self {
            _root: root,
            home,
            ctx,
        }
    }

    pub fn repo(&self) -> String {
        self.home.join("proj").display().to_string()
    }

    pub fn home(&self) -> String {
        self.home.display().to_string()
    }

    /// Replace `<HOME>` and `<REPO>` with the fixture's real paths.
    pub fn command(&self, template: &str) -> String {
        template
            .replace("<HOME>", &self.home())
            .replace("<REPO>", &self.repo())
    }

    pub fn verdict(&self, template: &str) -> (GateOutcome, String) {
        let command = self.command(template);
        let assessment = assess(&command, &self.ctx);
        (
            gate(&assessment, &Justification::default()),
            assessment.explanation(),
        )
    }

    // Not every test binary that includes this module compares outcomes.
    #[allow(dead_code)]
    pub fn check(&self, allow: bool, commands: &[&str]) {
        let wrong: Vec<String> = commands
            .iter()
            .filter_map(|template| {
                let (verdict, explanation) = self.verdict(template);
                (matches!(verdict, GateOutcome::Allow) != allow)
                    .then(|| format!("{template}: {explanation}"))
            })
            .collect();
        assert!(
            wrong.is_empty(),
            "expected allow={allow}:\n{}",
            wrong.join("\n")
        );
    }

    // Not every test binary that includes this module compares outcomes.
    #[allow(dead_code)]
    pub fn same_outcome(&self, a: &str, b: &str) {
        let (left, why_left) = self.verdict(a);
        let (right, why_right) = self.verdict(b);
        assert_eq!(
            std::mem::discriminant(&left),
            std::mem::discriminant(&right),
            "{a} => {why_left}\n{b} => {why_right}"
        );
    }
}
