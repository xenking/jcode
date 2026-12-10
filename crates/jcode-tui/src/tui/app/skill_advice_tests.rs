use super::*;
use crate::protocol::ModeStateSource;
use crate::tui::app::tests::create_test_app;

fn suggestion(skill: &str) -> SkillSuggestion {
    SkillSuggestion {
        id: "sug-7".into(),
        skill: skill.into(),
        reason: "fits the next step".into(),
        is_mode: false,
    }
}

#[test]
fn advice_follows_the_attached_session_and_mute() {
    let mut app = create_test_app();
    app.remote_session_id = Some("session_a".into());
    let advice = SkillAdvice {
        suggestion: Some(suggestion("review-helper")),
        mode_states: vec![ModeState {
            mode: "flow-mode".into(),
            state: "plan".into(),
            label: "Planning".into(),
            icon: None,
            source: ModeStateSource::Todo,
        }],
        muted: false,
    };

    app.apply_skill_advice("session_b", advice.clone());
    assert!(app.visible_skill_suggestion().is_none(), "other sessions are ignored");

    app.apply_skill_advice("session_a", advice.clone());
    assert_eq!(app.visible_skill_suggestion().unwrap().skill, "review-helper");
    assert!(app.active_mode_state().is_none(), "no pinned mode yet");
    app.active_skill = Some("flow-mode".into());
    assert_eq!(app.active_mode_state().unwrap().label, "Planning");

    app.apply_skill_advice(
        "session_a",
        SkillAdvice {
            muted: true,
            ..advice
        },
    );
    assert!(app.visible_skill_suggestion().is_none(), "muted hides the row");
}

#[test]
fn alt_s_focuses_and_enter_runs_the_skill_through_the_slash_path() {
    let mut app = create_test_app();
    app.is_remote = true;
    app.runtime_mode = crate::tui::app::AppRuntimeMode::RemoteClient;
    let temp = tempfile::tempdir().expect("skill dir");
    let skill_dir = temp.path().join(".jcode/skills/review-helper");
    std::fs::create_dir_all(&skill_dir).expect("skill dir");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review-helper\ndescription: Reviews changes\n---\nReview it.\n",
    )
    .expect("write skill");
    app.session.apply_workspace(crate::session::Workspace {
        working_dir: Some(temp.path().to_string_lossy().to_string()),
        ..app.session.workspace()
    });
    app.apply_skill_advice(
        "any",
        SkillAdvice {
            suggestion: Some(suggestion("review-helper")),
            ..SkillAdvice::default()
        },
    );
    app.input = "draft".into();
    app.cursor_pos = 5;

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _guard = rt.enter();
    let mut remote = RemoteConnection::dummy();
    remote.mark_history_loaded();
    let key = |app: &mut App, remote: &mut RemoteConnection, code, modifiers, alt| {
        rt.block_on(handle_skill_suggestion_key(app, remote, code, modifiers, alt))
            .expect("key")
    };

    // Plain keys pass through until the row has focus.
    assert!(!key(&mut app, &mut remote, KeyCode::Enter, KeyModifiers::NONE, None));
    assert!(key(
        &mut app,
        &mut remote,
        KeyCode::Char('s'),
        KeyModifiers::ALT,
        Some(KeyCode::Char('s'))
    ));
    assert!(app.skill_suggestion_has_focus());

    assert!(key(&mut app, &mut remote, KeyCode::Enter, KeyModifiers::NONE, None));
    assert_eq!(app.active_skill.as_deref(), Some("review-helper"));
    assert!(app.visible_skill_suggestion().is_none());
    assert_eq!((app.input.as_str(), app.cursor_pos), ("draft", 5), "draft kept");
}

#[test]
fn dismiss_and_mute_clear_the_row_locally() {
    let mut app = create_test_app();
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _guard = rt.enter();
    let mut remote = RemoteConnection::dummy();
    for code in [KeyCode::Char('d'), KeyCode::Char('m')] {
        app.apply_skill_advice(
            "any",
            SkillAdvice {
                suggestion: Some(suggestion("review-helper")),
                ..SkillAdvice::default()
            },
        );
        app.skill_suggestion_focused = true;
        assert!(
            rt.block_on(handle_skill_suggestion_key(
                &mut app,
                &mut remote,
                code,
                KeyModifiers::NONE,
                None
            ))
            .unwrap()
        );
        assert!(app.visible_skill_suggestion().is_none());
        assert!(!app.skill_suggestion_focused);
    }
}
