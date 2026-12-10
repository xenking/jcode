use super::*;
use crate::skill::{SkillRegistry, SkillSource};
use std::path::PathBuf;

fn parse(frontmatter: &str) -> crate::skill::Skill {
    SkillRegistry::parse_skill_content(
        &format!("---\n{frontmatter}---\n\nBody\n"),
        PathBuf::from("/tmp/advice/SKILL.md"),
        SkillSource::User,
    )
    .expect("parse skill")
}

fn state(id: &str, label: &str, icon: Option<&str>) -> SkillState {
    SkillState {
        id: id.into(),
        label: label.into(),
        icon: icon.map(str::to_owned),
    }
}

fn registry(skills: &[&str]) -> SkillRegistry {
    let mut registry = SkillRegistry::default();
    for frontmatter in skills {
        registry.insert_loaded_skill(parse(frontmatter));
    }
    registry
}

fn todo(content: &str, status: &str, group: Option<&str>, stage: Option<u32>) -> TodoItem {
    TodoItem {
        content: content.into(),
        status: status.into(),
        priority: "high".into(),
        id: content.into(),
        group: group.map(str::to_owned),
        stage,
        ..Default::default()
    }
}

fn verdict(skill: Option<&str>, confidence: f64, state: Option<&str>) -> JudgeVerdict {
    JudgeVerdict {
        skill: skill.map(str::to_owned),
        reason: "fits".into(),
        confidence,
        state: state.map(str::to_owned),
    }
}

const FLOW_MODE: &str = "name: flow-mode\ndescription: A staged workflow\nsuggests: review-helper, test-helper\nstates:\n  - plan | Planning | P\n  - build | Building\n  - verify\n";

#[test]
fn frontmatter_reads_suggests_and_states_in_both_list_forms() {
    let skill = parse(FLOW_MODE);
    assert_eq!(skill.suggests(), ["review-helper", "test-helper"]);
    assert_eq!(
        skill.states(),
        [
            state("plan", "Planning", Some("P")),
            state("build", "Building", None),
            state("verify", "verify", None),
        ]
    );

    let sequence = parse(
        "name: seq\ndescription: d\nsuggests:\n  - one\n  - two\nstates: [plan, ship]\n",
    );
    assert_eq!(sequence.suggests(), ["one", "two"]);
    assert_eq!(
        sequence.states(),
        [state("plan", "plan", None), state("ship", "ship", None)]
    );

    let plain = parse("name: plain\ndescription: d\n");
    assert!(plain.suggests().is_empty() && plain.states().is_empty());

    let listing = skill.listing_entry();
    assert_eq!(listing["suggests"], serde_json::json!(["review-helper", "test-helper"]));
    assert_eq!(
        listing["states"][0],
        serde_json::json!({"id": "plan", "label": "Planning", "icon": "P"})
    );
    assert_eq!(listing["states"][1], serde_json::json!({"id": "build", "label": "Building"}));
}

#[test]
fn lenient_frontmatter_still_reads_suggests_and_states() {
    // `: ` inside an unquoted description is invalid YAML, so this takes the
    // lenient path.
    let skill = parse(
        "name: loose\ndescription: Steps: plan then build\nsuggests: [a, b]\nstates:\n  - plan | Plan\n  - build\n",
    );
    assert_eq!(skill.description, "Steps: plan then build");
    assert_eq!(skill.suggests(), ["a", "b"]);
    assert_eq!(
        skill.states(),
        [state("plan", "Plan", None), state("build", "build", None)]
    );
}

#[test]
fn candidates_follow_pinned_mode_suggests_or_the_whole_catalog() {
    let registry = registry(&[
        FLOW_MODE,
        "name: review-helper\ndescription: Reviews\n",
        "name: test-helper\ndescription: Tests\n",
        "name: hidden-helper\ndescription: Hidden\ndisable-model-invocation: true\n",
        "name: other-mode\ndescription: Another mode\nmode: true\n",
    ]);
    let none = BTreeSet::new();

    let unpinned: Vec<_> = candidates(&registry, &[], &none)
        .into_iter()
        .map(|c| (c.name, c.is_mode))
        .collect();
    assert_eq!(
        unpinned,
        [
            ("flow-mode".to_owned(), true),
            ("hidden-helper".to_owned(), false),
            ("other-mode".to_owned(), true),
            ("review-helper".to_owned(), false),
            ("test-helper".to_owned(), false),
        ]
    );

    let pinned = pinned_modes(&registry, &["flow-mode".into()]);
    let names = |excluded: &BTreeSet<String>| -> Vec<String> {
        candidates(&registry, &pinned, excluded)
            .into_iter()
            .map(|c| c.name)
            .collect()
    };
    assert_eq!(names(&none), ["review-helper", "test-helper"]);
    let excluded = BTreeSet::from(["review-helper".to_owned()]);
    assert_eq!(names(&excluded), ["test-helper"]);

    let mut state = AdviceState::default();
    state.sync_pins(pinned);
    assert!(state.excluded("").contains("flow-mode"));
}

#[test]
fn mode_state_comes_from_todos_before_the_judge() {
    let states = vec![
        state("plan", "Planning", None),
        state("build", "Building", Some("B")),
        state("phase-2", "Second", None),
    ];
    let mut advice = AdviceState::default();
    advice.sync_pins(vec![PinnedMode {
        name: "flow-mode".into(),
        states: states.clone(),
        suggests: Vec::new(),
    }]);

    // No todos and no judge: no state.
    assert!(advice.snapshot(&[]).mode_states.is_empty());

    // The judge fills in when todos say nothing.
    advice.apply_verdict(&verdict(None, 0.0, Some("PLAN")), &[], 0.6, "");
    let judged = advice.snapshot(&[todo("unrelated", "in_progress", None, None)]);
    assert_eq!(judged.mode_states[0].state, "plan");
    assert_eq!(judged.mode_states[0].source, ModeStateSource::Judge);

    // An in-progress item named after a state wins, case-insensitively.
    let item = advice.snapshot(&[todo("Build", "in_progress", None, None)]);
    assert_eq!(
        item.mode_states[0],
        ModeState {
            mode: "flow-mode".into(),
            state: "build".into(),
            label: "Building".into(),
            icon: Some("B".into()),
            source: ModeStateSource::Todo,
        }
    );

    // A lane of open work in the active phase.
    let lane = advice.snapshot(&[
        todo("done", "completed", Some("plan"), Some(1)),
        todo("write code", "pending", Some("build"), Some(2)),
    ]);
    assert_eq!(lane.mode_states[0].state, "build");

    // The active phase itself.
    let phase = advice.snapshot(&[
        todo("a", "completed", None, Some(1)),
        todo("b", "pending", None, Some(2)),
    ]);
    assert_eq!(phase.mode_states[0].state, "phase-2");
    assert_eq!(phase.mode_states[0].source, ModeStateSource::Todo);

    // An undeclared judge state is ignored.
    let mut fresh = AdviceState::default();
    fresh.sync_pins(advice.modes().to_vec());
    fresh.apply_verdict(&verdict(None, 0.0, Some("unknown")), &[], 0.6, "");
    assert!(fresh.snapshot(&[]).mode_states.is_empty());
}

#[test]
fn suggestion_requires_threshold_candidate_and_not_excluded() {
    let candidates = vec![
        Candidate {
            name: "review-helper".into(),
            description: "Reviews".into(),
            is_mode: false,
        },
        Candidate {
            name: "flow-mode".into(),
            description: "Flow".into(),
            is_mode: true,
        },
    ];
    let mut advice = AdviceState::default();

    advice.apply_verdict(&verdict(Some("review-helper"), 0.59, None), &candidates, 0.6, "");
    assert!(advice.snapshot(&[]).suggestion.is_none(), "below threshold");

    advice.apply_verdict(&verdict(Some("not-a-candidate"), 0.9, None), &candidates, 0.6, "");
    assert!(advice.snapshot(&[]).suggestion.is_none(), "unknown skill");

    advice.apply_verdict(&verdict(Some("flow-mode"), 0.6, None), &candidates, 0.6, "");
    let shown = advice.snapshot(&[]).suggestion.expect("at threshold");
    assert_eq!((shown.skill.as_str(), shown.is_mode), ("flow-mode", true));

    // The same skill keeps its id; a null verdict clears it.
    advice.apply_verdict(&verdict(Some("flow-mode"), 0.8, None), &candidates, 0.6, "");
    assert_eq!(advice.snapshot(&[]).suggestion.unwrap().id, shown.id);
    advice.apply_verdict(&verdict(None, 0.9, None), &candidates, 0.6, "");
    assert!(advice.snapshot(&[]).suggestion.is_none());

    // Used and pinned skills are never proposed; using a pending one resolves it.
    advice.apply_verdict(&verdict(Some("review-helper"), 0.9, None), &candidates, 0.6, "");
    assert!(advice.snapshot(&[]).suggestion.is_some());
    advice.mark_used("review-helper");
    assert!(advice.snapshot(&[]).suggestion.is_none());
    advice.apply_verdict(&verdict(Some("review-helper"), 0.9, None), &candidates, 0.6, "");
    assert!(advice.snapshot(&[]).suggestion.is_none());
}

#[test]
fn turn_cadence_counts_turns_and_runs_on_task_change() {
    let mut advice = AdviceState::default();
    assert!(!advice.note_turn(3, ""));
    assert!(!advice.note_turn(3, ""));
    assert!(advice.note_turn(3, ""));
    assert!(!advice.note_turn(3, ""));
    assert!(advice.note_turn(3, "plan#2"), "task change runs early");
    assert!(!advice.note_turn(3, "plan#2"));
    assert!(!advice.note_turn(0, "plan#2"), "zero disables the cadence");
}

#[test]
fn verdict_parser_is_strict_about_shape_and_range() {
    let parsed = parse_verdict(
        "```json\n{\"skill\": \"/review-helper\", \"reason\": \" ok \", \"confidence\": 0.7, \"state\": null}\n```",
    )
    .unwrap();
    assert_eq!(parsed, {
        let mut expected = verdict(Some("review-helper"), 0.7, None);
        expected.reason = "ok".into();
        expected
    });
    assert!(parse_verdict("no json here").is_err());
    assert!(parse_verdict("{\"skill\": null}").is_err(), "confidence is required");
    assert!(parse_verdict("{\"skill\": null, \"confidence\": 1.5}").is_err());
    assert!(parse_verdict("{\"skill\": 3, \"confidence\": 0.5}").is_err());
}

#[test]
fn prompt_lists_digest_candidates_states_and_exclusions() {
    let input = JudgeInput {
        turns: vec![TurnDigest {
            user: "add a parser".into(),
            assistant: "Added it.".into(),
            tools: vec!["read".into(), "edit".into()],
        }],
        candidates: vec![Candidate {
            name: "review-helper".into(),
            description: "Reviews".into(),
            is_mode: false,
        }],
        modes: vec![PinnedMode {
            name: "flow-mode".into(),
            states: vec![state("plan", "Planning", None)],
            suggests: Vec::new(),
        }],
        used: vec!["flow-mode".into()],
        dismissed: vec!["test-helper".into()],
    };
    let (system, user) = render_prompt(&input);
    assert!(system.contains("\"confidence\""));
    for needle in [
        "User: add a parser",
        "Tools: read, edit",
        "Assistant: Added it.",
        "- review-helper: Reviews",
        "- flow-mode: plan (Planning)",
        "Used skills: flow-mode",
        "Dismissed skills: test-helper",
    ] {
        assert!(user.contains(needle), "missing {needle:?} in {user}");
    }
    assert!(input.has_work(true), "states alone justify a call");
    assert!(!JudgeInput::default().has_work(false));
}

#[test]
fn dismissals_and_mute_persist_in_the_session_store() {
    let _lock = crate::storage::lock_test_env();
    let dir = tempfile::tempdir().unwrap();
    struct RestoreHome(Option<std::ffi::OsString>);
    impl Drop for RestoreHome {
        fn drop(&mut self) {
            match self.0.take() {
                Some(home) => crate::env::set_var("JCODE_HOME", home),
                None => crate::env::remove_var("JCODE_HOME"),
            }
        }
    }
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", dir.path());

    let session = "advice_persist";
    let candidates = vec![Candidate {
        name: "review-helper".into(),
        description: "Reviews".into(),
        is_mode: false,
    }];
    let propose = |task: &str| {
        update(session, |state| {
            state.apply_verdict(&verdict(Some("review-helper"), 0.9, None), &candidates, 0.6, task)
        })
        .unwrap();
        snapshot(session).suggestion
    };

    let first = propose("task-a").expect("proposed");
    // A stale id changes nothing.
    assert!(!update(session, |state| state.dismiss("sug-999", false, "task-a")).unwrap());
    assert!(update(session, |state| state.dismiss(&first.id, false, "task-a")).unwrap());
    assert!(snapshot(session).suggestion.is_none());

    // The dismissal survives a reload and blocks this task only.
    assert_eq!(load(session).dismissed_for("task-a"), ["review-helper"]);
    assert!(propose("task-a").is_none());
    let again = propose("task-b").expect("a new task may propose it again");
    assert_ne!(again.id, first.id);

    assert!(update(session, |state| state.dismiss(&again.id, true, "task-b")).unwrap());
    let muted = snapshot(session);
    assert!(muted.muted && muted.suggestion.is_none());
    assert!(load(session).is_muted());
    assert!(propose("task-c").is_none(), "muted sessions get no suggestions");

    assert!(update(session, |state| state.dismiss("x", false, "")).is_ok());
    assert!(store_path("../escape").is_err());
}
