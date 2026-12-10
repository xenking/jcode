use super::*;
use crate::protocol::ModeStateSource;
use crate::tui::app::App;
use crate::tui::app::tests::create_test_app;
use crate::tui::backend::RemoteConnection;

fn suggestion(skill: &str) -> SkillSuggestion {
    SkillSuggestion {
        id: "sug-7".into(),
        skill: skill.into(),
        reason: "fits the next step".into(),
        is_mode: false,
    }
}

fn pending(skill: &str) -> SkillAdvice {
    SkillAdvice {
        suggestion: Some(suggestion(skill)),
        ..SkillAdvice::default()
    }
}

/// Runtime commands the client wrote, as `(command, args)`.
fn sent_runtime_commands(
    rt: &tokio::runtime::Runtime,
    peer: &mut tokio::io::BufReader<crate::transport::ReadHalf>,
) -> Vec<(String, Vec<String>)> {
    use tokio::io::AsyncBufReadExt;
    let mut sent = Vec::new();
    loop {
        let mut line = String::new();
        let read = rt.block_on(tokio::time::timeout(
            std::time::Duration::from_millis(50),
            peer.read_line(&mut line),
        ));
        if !matches!(read, Ok(Ok(n)) if n > 0) {
            return sent;
        }
        if let Ok(crate::protocol::Request::RuntimeCommand { command, args, .. }) =
            serde_json::from_str(&line)
        {
            sent.push((command, args));
        }
    }
}

#[test]
fn advice_follows_the_attached_session_and_mute() {
    let mut view = SkillAdviceView::default();
    let advice = SkillAdvice {
        mode_states: vec![ModeState {
            mode: "flow-mode".into(),
            state: "plan".into(),
            label: "Planning".into(),
            icon: None,
            source: ModeStateSource::Todo,
        }],
        ..pending("review-helper")
    };
    let current = Some("session_a");

    view.apply(current, "session_b", advice.clone());
    assert!(
        view.suggestion(current).is_none(),
        "other sessions are ignored"
    );

    view.apply(current, "session_a", advice.clone());
    assert_eq!(view.suggestion(current).unwrap().skill, "review-helper");
    assert!(view.mode_state(current, None).is_none(), "no pinned mode");
    assert_eq!(
        view.mode_state(current, Some("flow-mode")).unwrap().label,
        "Planning"
    );

    let left = Some("session_c");
    assert!(view.suggestion(left).is_none(), "left session's advice");
    assert!(view.mode_state(left, Some("flow-mode")).is_none());

    view.apply(
        current,
        "session_a",
        SkillAdvice {
            muted: true,
            ..advice
        },
    );
    assert!(view.suggestion(current).is_none(), "muted hides the row");
}

#[test]
fn row_keys_focus_accept_dismiss_and_mute() {
    let none = KeyModifiers::NONE;
    let alt_s = Some(KeyCode::Char('s'));
    let mut view = SkillAdviceView::default();
    view.apply(None, "s", pending("review-helper"));

    assert_eq!(
        view.key(None, KeyCode::Enter, none, None),
        SuggestionKey::Pass
    );
    assert_eq!(
        view.key(None, KeyCode::Char('s'), KeyModifiers::ALT, alt_s),
        SuggestionKey::Focused
    );
    assert!(view.has_focus(None));
    assert_eq!(
        view.key(None, KeyCode::Esc, none, None),
        SuggestionKey::Consumed
    );
    assert!(!view.has_focus(None));
    assert!(view.suggestion(None).is_some(), "Esc keeps the suggestion");

    view.key(None, KeyCode::Char('s'), KeyModifiers::ALT, alt_s);
    assert_eq!(
        view.key(None, KeyCode::Char('x'), none, None),
        SuggestionKey::Pass,
        "other keys return to the composer"
    );

    view.key(None, KeyCode::Char('s'), KeyModifiers::ALT, alt_s);
    assert_eq!(
        view.key(None, KeyCode::Enter, none, None),
        SuggestionKey::Accept("review-helper".into())
    );
    assert!(view.suggestion(None).is_none());

    for (key, mute) in [('d', false), ('m', true)] {
        view.apply(None, "s", pending("review-helper"));
        view.key(None, KeyCode::Char('s'), KeyModifiers::ALT, alt_s);
        let mut args = vec!["dismiss".to_owned(), "sug-7".to_owned()];
        if mute {
            args.push("--mute".into());
        }
        assert_eq!(
            view.key(None, KeyCode::Char(key), none, None),
            SuggestionKey::Dismiss { args, mute }
        );
        assert!(view.suggestion(None).is_none(), "hidden right away");
    }

    let mut empty = SkillAdviceView::default();
    assert_eq!(
        empty.key(None, KeyCode::Char('s'), KeyModifiers::ALT, alt_s),
        SuggestionKey::Pass,
        "Alt+S is free without a suggestion"
    );
}

#[test]
fn accept_sends_the_typed_slash_path_and_keeps_the_draft() {
    let mut app: App = create_test_app();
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
    let session = app.remote_session_id.clone();
    app.skill_advice
        .apply(session.as_deref(), "any", pending("review-helper"));
    app.input = "draft".into();
    app.cursor_pos = 5;

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let _guard = rt.enter();
    let mut remote = RemoteConnection::dummy();
    remote.mark_history_loaded();
    let (peer, _peer_write) = remote.take_dummy_peer().unwrap().into_split();
    let mut peer = tokio::io::BufReader::new(peer);
    let mut key = |app: &mut App, code, modifiers| {
        rt.block_on(super::super::handle_remote_key_internal(
            app,
            code,
            modifiers,
            &mut remote,
            None,
        ))
        .expect("key")
    };

    key(&mut app, KeyCode::Char('s'), KeyModifiers::ALT);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        sent_runtime_commands(&rt, &mut peer),
        [(
            "mode".to_owned(),
            vec![
                "--invoke-skill".into(),
                "review-helper".into(),
                String::new()
            ]
        )]
    );
    assert_eq!(
        (app.input.as_str(), app.cursor_pos),
        ("draft", 5),
        "draft kept"
    );

    app.skill_advice
        .apply(session.as_deref(), "any", pending("review-helper"));
    key(&mut app, KeyCode::Char('s'), KeyModifiers::ALT);
    key(&mut app, KeyCode::Char('m'), KeyModifiers::NONE);
    assert_eq!(
        sent_runtime_commands(&rt, &mut peer),
        [(
            "skill_suggestion".to_owned(),
            vec!["dismiss".into(), "sug-7".into(), "--mute".into()]
        )]
    );
    assert_eq!(app.input, "draft", "row keys never reach the composer");
}
