use super::judge::{JudgeInput, JudgeVerdict, SYSTEM};
use super::*;
use crate::skill::{SkillRegistry, SkillSource, SkillState};
use jcode_protocol::{ModeState, ModeStateSource};
use std::collections::BTreeSet;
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

fn candidate(name: &str, is_mode: bool) -> Candidate {
    Candidate {
        name: name.into(),
        description: format!("Helps with {name}"),
        is_mode,
    }
}

/// Runs `test` with `JCODE_HOME` pointing at a fresh directory.
fn with_home(test: impl FnOnce()) {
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
    test();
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

    let sequence =
        parse("name: seq\ndescription: d\nsuggests:\n  - one\n  - two\nstates: [plan, ship]\n");
    assert_eq!(sequence.suggests(), ["one", "two"]);
    assert_eq!(
        sequence.states(),
        [state("plan", "plan", None), state("ship", "ship", None)]
    );

    let plain = parse("name: plain\ndescription: d\n");
    assert!(plain.suggests().is_empty() && plain.states().is_empty());

    let listing = skill.listing_entry();
    assert_eq!(
        listing["suggests"],
        serde_json::json!(["review-helper", "test-helper"])
    );
    assert_eq!(
        listing["states"][0],
        serde_json::json!({"id": "plan", "label": "Planning", "icon": "P"})
    );
    assert_eq!(
        listing["states"][1],
        serde_json::json!({"id": "build", "label": "Building"})
    );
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

    let unpinned: Vec<_> = Candidate::offered(&registry, &[], &none)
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

    let pinned = PinnedMode::from_registry(&registry, &["flow-mode".into()]);
    let names = |excluded: &BTreeSet<String>| -> Vec<String> {
        Candidate::offered(&registry, &pinned, excluded)
            .into_iter()
            .map(|c| c.name)
            .collect()
    };
    assert_eq!(names(&none), ["review-helper", "test-helper"]);
    let excluded = BTreeSet::from(["review-helper".to_owned()]);
    assert_eq!(names(&excluded), ["test-helper"]);

    let mut advice = AdviceState::default();
    advice.sync_pins(pinned);
    assert!(advice.excluded("").contains("flow-mode"));
}

#[test]
fn mode_state_comes_from_todos_before_the_judge() {
    let flow_mode = || PinnedMode {
        name: "flow-mode".into(),
        states: vec![
            state("plan", "Planning", None),
            state("build", "Building", Some("B")),
            state("phase-2", "Second", None),
        ],
        suggests: Vec::new(),
    };
    let mut advice = AdviceState::default();
    advice.sync_pins(vec![flow_mode()]);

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
    fresh.sync_pins(vec![flow_mode()]);
    fresh.apply_verdict(&verdict(None, 0.0, Some("unknown")), &[], 0.6, "");
    assert!(fresh.snapshot(&[]).mode_states.is_empty());
}

#[test]
fn suggestion_requires_threshold_candidate_and_not_excluded() {
    let candidates = [
        candidate("review-helper", false),
        candidate("flow-mode", true),
    ];
    let mut advice = AdviceState::default();

    advice.apply_verdict(
        &verdict(Some("review-helper"), 0.59, None),
        &candidates,
        0.6,
        "",
    );
    assert!(advice.snapshot(&[]).suggestion.is_none(), "below threshold");

    advice.apply_verdict(
        &verdict(Some("not-a-candidate"), 0.9, None),
        &candidates,
        0.6,
        "",
    );
    assert!(advice.snapshot(&[]).suggestion.is_none(), "unknown skill");

    advice.apply_verdict(&verdict(Some("flow-mode"), 0.6, None), &candidates, 0.6, "");
    let shown = advice.snapshot(&[]).suggestion.expect("at threshold");
    assert_eq!((shown.skill.as_str(), shown.is_mode), ("flow-mode", true));

    // The same skill keeps its id; a null verdict clears it.
    advice.apply_verdict(&verdict(Some("flow-mode"), 0.8, None), &candidates, 0.6, "");
    assert_eq!(advice.snapshot(&[]).suggestion.unwrap().id, shown.id);
    advice.apply_verdict(&verdict(None, 0.9, None), &candidates, 0.6, "");
    assert!(advice.snapshot(&[]).suggestion.is_none());

    // Used skills are never proposed; using a pending one resolves it.
    advice.apply_verdict(
        &verdict(Some("review-helper"), 0.9, None),
        &candidates,
        0.6,
        "",
    );
    assert!(advice.snapshot(&[]).suggestion.is_some());
    advice.mark_used("review-helper");
    assert!(advice.snapshot(&[]).suggestion.is_none());
    advice.apply_verdict(
        &verdict(Some("review-helper"), 0.9, None),
        &candidates,
        0.6,
        "",
    );
    assert!(advice.snapshot(&[]).suggestion.is_none());
}

#[test]
fn turn_cadence_counts_turns_and_runs_on_task_change() {
    let mut advice = AdviceState::default();
    use super::state::Trigger;
    assert_eq!(advice.note_turn(3, ""), None);
    assert_eq!(advice.note_turn(3, ""), None);
    assert_eq!(advice.note_turn(3, ""), Some(Trigger::Cadence));
    assert_eq!(advice.note_turn(3, ""), None);
    assert_eq!(
        advice.note_turn(3, "plan#2"),
        Some(Trigger::TaskChange),
        "task change runs early"
    );
    assert_eq!(advice.note_turn(3, "plan#2"), None);
    assert_eq!(
        advice.note_turn(0, "plan#2"),
        None,
        "zero disables the cadence"
    );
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
    assert!(
        parse_verdict("{\"skill\": null}").is_err(),
        "confidence is required"
    );
    assert!(parse_verdict("{\"skill\": null, \"confidence\": 1.5}").is_err());
    assert!(parse_verdict("{\"skill\": 3, \"confidence\": 0.5}").is_err());
}

#[test]
fn prompt_lists_digest_candidates_states_and_exclusions() {
    let mut turn = TurnDigest::new("  add a parser ");
    turn.push_tool("read");
    turn.push_tool("edit");
    turn.set_reply("Added it.");
    turn.set_reply("   ");
    let input = JudgeInput::new(
        vec![candidate("review-helper", false)],
        vec![PinnedMode {
            name: "flow-mode".into(),
            states: vec![state("plan", "Planning", None)],
            suggests: Vec::new(),
        }],
        vec!["flow-mode".into()],
        vec!["test-helper".into()],
    )
    .with_turns(vec![turn]);
    let user = input.render();
    assert!(SYSTEM.contains("\"confidence\""));
    for needle in [
        "User: add a parser\n",
        "Tools: read, edit",
        "Assistant: Added it.",
        "- review-helper: Helps with review-helper",
        "- flow-mode: plan (Planning)",
        "Used skills: flow-mode",
        "Dismissed skills: test-helper",
    ] {
        assert!(user.contains(needle), "missing {needle:?} in {user}");
    }
    let long = JudgeInput::default()
        .with_turns(vec![TurnDigest::new(&"x".repeat(2_000))])
        .render();
    assert!(long.contains(&"x".repeat(500)) && !long.contains(&"x".repeat(501)));
}

#[test]
fn judge_input_exists_only_when_a_call_could_change_something() {
    let registry = registry(&["name: review-helper\ndescription: Reviews\n"]);
    let mut advice = AdviceState::default();
    assert!(
        advice.judge_input(&registry, "", None).is_some(),
        "a candidate"
    );
    assert!(
        advice
            .judge_input(&registry, "", Some("review-helper"))
            .is_none(),
        "the active skill is never offered"
    );
    advice.set_muted(true);
    assert!(advice.judge_input(&registry, "", None).is_none(), "muted");
    advice.sync_pins(vec![PinnedMode {
        name: "flow-mode".into(),
        states: vec![state("plan", "Planning", None)],
        suggests: Vec::new(),
    }]);
    assert!(
        advice.judge_input(&registry, "", None).is_some(),
        "states alone justify a call"
    );
}

#[test]
fn judge_runs_every_third_turn_and_dismissals_and_mute_persist() {
    with_home(|| {
        let session = "advice_persist";
        let registry = registry(&[
            "name: review-helper\ndescription: Reviews\n",
            "name: test-helper\ndescription: Tests\n",
        ]);
        let task_a = TodoView::default();
        let task_b = TodoView::new(Vec::new(), Some("Other task".into()));
        let digests = || vec![TurnDigest::new("go")];
        let plan =
            |todos: &TodoView| plan_judge(session, 3, todos, &registry, None, digests).unwrap();

        assert!(plan(&task_a).is_none());
        assert!(plan(&task_a).is_none());
        let request = plan(&task_a).expect("third turn runs the judge");
        assert!(request.user_prompt().contains("- review-helper: Reviews"));
        assert!(request.system_prompt().contains("JSON"));
        // A malformed reply is dropped and changes nothing.
        assert!(request.apply(session, "not json", 0.6).is_err());
        assert!(snapshot(session, &task_a).suggestion.is_none());
        let reply =
            r#"{"skill": "review-helper", "reason": "fits", "confidence": 0.9, "state": null}"#;
        request.apply(session, reply, 0.6).unwrap();
        let first = snapshot(session, &task_a).suggestion.expect("proposed");

        // A stale id changes nothing; the real one is dismissed for this task.
        assert!(!dismiss(session, "sug-999", false, &task_a).unwrap());
        assert!(dismiss(session, &first.id, false, &task_a).unwrap());
        assert!(snapshot(session, &task_a).suggestion.is_none());
        assert_eq!(
            load(session).dismissed_for(&task_a.task()),
            ["review-helper"]
        );

        // The dismissal survives a reload: the next prompt names it and the
        // skill is no candidate for this task.
        for _ in 0..2 {
            assert!(plan(&task_a).is_none());
        }
        let request = plan(&task_a).unwrap();
        assert!(
            request
                .user_prompt()
                .contains("Dismissed skills: review-helper")
        );
        assert!(!request.user_prompt().contains("- review-helper:"));
        request.apply(session, reply, 0.6).unwrap();
        assert!(snapshot(session, &task_a).suggestion.is_none());

        // A new task may propose it again, and the task change runs early.
        let request = plan(&task_b).expect("task change runs the judge");
        request.apply(session, reply, 0.6).unwrap();
        let again = snapshot(session, &task_b).suggestion.expect("new task");
        assert_ne!(again.id, first.id);

        // Mute persists and blocks suggestions; unmute lifts it.
        assert!(dismiss(session, &again.id, true, &task_b).unwrap());
        let muted = snapshot(session, &task_b);
        assert!(muted.muted && muted.suggestion.is_none());
        assert!(
            snapshot(session, &TodoView::default()).muted,
            "mute persists"
        );
        set_muted(session, false).unwrap();
        assert!(!snapshot(session, &task_b).muted);

        // Using a skill excludes it from every later candidate list, and with
        // nothing left to propose the judge is not called at all.
        record_used(session, "test-helper").unwrap();
        for _ in 0..3 {
            assert!(plan(&task_b).is_none());
        }
        assert!(store_path("../escape").is_err());
    });
}

#[test]
fn pinned_modes_are_recorded_and_resolve_an_accepted_suggestion() {
    with_home(|| {
        let session = "advice_pins";
        let registry = registry(&[FLOW_MODE, "name: review-helper\ndescription: Reviews\n"]);
        let todos = TodoView::new(vec![todo("build", "in_progress", None, None)], None);
        record_pins(session, &registry, &["flow-mode".into()]).unwrap();
        assert_eq!(snapshot(session, &todos).mode_states[0].label, "Building");

        let request = plan_judge(session, 1, &todos, &registry, Some("flow-mode"), Vec::new)
            .unwrap()
            .expect("states justify a call");
        assert!(request.user_prompt().contains("- review-helper:"));
        assert!(
            !request
                .user_prompt()
                .contains("- flow-mode (mode): A staged workflow")
        );
        assert!(
            request
                .user_prompt()
                .contains("- flow-mode: plan (Planning)")
        );
        request
            .apply(
                session,
                r#"{"skill": "review-helper", "reason": "r", "confidence": 1.0, "state": "verify"}"#,
                0.6,
            )
            .unwrap();
        assert!(snapshot(session, &todos).suggestion.is_some());
        record_pins(
            session,
            &registry,
            &["flow-mode".into(), "review-helper".into()],
        )
        .unwrap();
        let accepted = snapshot(session, &TodoView::default());
        assert!(accepted.suggestion.is_none(), "pinning resolves it");
        assert_eq!(accepted.mode_states[0].state, "verify", "judge state");
        assert_eq!(accepted.mode_states[0].source, ModeStateSource::Judge);
    });
}

#[test]
fn accepting_marks_the_skill_used_and_ignores_stale_ids() {
    with_home(|| {
        let session = "advice_accept";
        let registry = registry(&["name: review-helper\ndescription: Reviews\n"]);
        let todos = TodoView::default();
        let request = plan_judge(session, 1, &todos, &registry, None, Vec::new)
            .unwrap()
            .expect("a candidate");
        let reply =
            r#"{"skill": "review-helper", "reason": "r", "confidence": 0.9, "state": null}"#;
        request.apply(session, reply, 0.6).unwrap();
        let pending = snapshot(session, &todos).suggestion.unwrap();

        let before = load(session);
        assert_eq!(accept(session, "sug-404").unwrap(), None);
        assert_eq!(load(session), before, "a stale id changes nothing");

        assert_eq!(
            accept(session, &pending.id).unwrap().as_deref(),
            Some("review-helper")
        );
        assert!(snapshot(session, &todos).suggestion.is_none());
        assert_eq!(accept(session, &pending.id).unwrap(), None, "only once");
        assert!(
            plan_judge(session, 1, &todos, &registry, None, Vec::new)
                .unwrap()
                .is_none(),
            "an accepted skill is never offered again"
        );
    });
}

#[test]
fn reading_a_skill_file_by_path_marks_it_used() {
    with_home(|| {
        let session = "advice_read_path";
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("skills").join("review-helper");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let skill_md = skill_dir.join("SKILL.md");
        std::fs::write(
            &skill_md,
            "---\nname: review-helper\ndescription: Reviews\n---\nBody\n",
        )
        .unwrap();
        let mut registry = SkillRegistry::default();
        registry.insert_loaded_skill(
            SkillRegistry::parse_skill_content(
                &std::fs::read_to_string(&skill_md).unwrap(),
                skill_md.clone(),
                SkillSource::User,
            )
            .unwrap(),
        );
        let todos = TodoView::default();

        // Another file, even in the skill's directory, is not a load.
        let notes = skill_dir.join("notes.md");
        std::fs::write(&notes, "notes").unwrap();
        assert_eq!(record_skill_read(session, &notes, &registry).unwrap(), None);
        assert_eq!(
            registry.skill_file_label(&notes).as_deref(),
            Some("review-helper/notes.md")
        );

        // A different spelling of the same path still resolves.
        let spelled = skill_dir.join("..").join("review-helper").join("SKILL.md");
        assert_eq!(
            record_skill_read(session, &spelled, &registry)
                .unwrap()
                .as_deref(),
            Some("review-helper")
        );
        assert!(
            plan_judge(session, 1, &todos, &registry, None, Vec::new)
                .unwrap()
                .is_none(),
            "a skill read by path is no longer a candidate"
        );
    });
}

#[test]
fn judge_log_line_reports_the_run_without_the_digest() {
    with_home(|| {
        let session = "advice_log_line";
        let registry = registry(&["name: review-helper\ndescription: Reviews\n"]);
        let todos = TodoView::default();
        let secret = "SECRET-DIGEST-TEXT";
        let plan = || {
            plan_judge(session, 1, &todos, &registry, None, || {
                vec![TurnDigest::new(secret)]
            })
            .unwrap()
            .expect("due")
        };
        let request = plan();
        assert!(request.user_prompt().contains(secret));
        let reply = format!(
            r#"{{"skill": "review-helper", "reason": "{secret}", "confidence": 0.82, "state": null}}"#
        );
        let line = request.finish(
            session,
            "openai:test-model",
            std::time::Duration::from_millis(1712),
            Ok(reply),
            0.6,
        );
        assert!(!line.contains(secret), "{line}");
        for part in [
            "session=advice_log_line",
            "trigger=cadence",
            "model=openai:test-model",
            "latency_ms=1712",
            "input_tokens~",
            "output_tokens~",
            "candidates=1",
            "skill=review-helper",
            "confidence=0.82",
            "state=null",
            "result=shown",
        ] {
            assert!(line.contains(part), "missing {part} in {line}");
        }

        let line = plan().finish(
            session,
            "m",
            std::time::Duration::ZERO,
            Ok("not json".into()),
            0.6,
        );
        assert!(
            line.ends_with("result=dropped reason=malformed_reply"),
            "{line}"
        );
        let line = plan().finish(
            session,
            "m",
            std::time::Duration::ZERO,
            Err(anyhow::anyhow!("connection reset")),
            0.6,
        );
        assert!(
            line.contains("reason=sidecar_error error=\"connection reset\""),
            "{line}"
        );
        let low = r#"{"skill": "review-helper", "reason": "r", "confidence": 0.3, "state": null}"#;
        let line = plan().finish(session, "m", std::time::Duration::ZERO, Ok(low.into()), 0.6);
        assert!(
            line.ends_with("result=dropped reason=below_threshold"),
            "{line}"
        );
    });
}

#[test]
fn digest_renders_the_answered_question_and_skill_files() {
    let mut turn = TurnDigest::new("plan the release");
    turn.push_choice("Q: Which workflow?\n→ Flow guide");
    turn.push_skill_file("flow-guide/SKILL.md");
    turn.push_skill_file("flow-guide/SKILL.md");
    let prompt = JudgeInput::default().with_turns(vec![turn]).render();
    assert!(
        prompt.contains("Asked: Q: Which workflow? → Flow guide"),
        "{prompt}"
    );
    assert!(
        prompt.contains("Skill files read: flow-guide/SKILL.md\n"),
        "{prompt}"
    );
    assert!(SYSTEM.contains("already following"));
}
