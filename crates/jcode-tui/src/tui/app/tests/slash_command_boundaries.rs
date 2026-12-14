#[test]
fn fork_hidden_slash_commands_leave_menu_help_and_completion() {
    let mut app = create_test_app();
    app.set_input_for_test("/");
    let menu = app.command_suggestions();
    assert!(menu.iter().any(|(name, _)| name == "/help"));

    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 350))
        .expect("help test terminal");
    app.help_scroll = Some(0);
    terminal
        .draw(|frame| crate::tui::ui::draw(frame, &app))
        .expect("draw help overlay");
    let overlay: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    assert!(overlay.contains("/help <command>"));
    assert!(overlay.contains("/quit"));

    for (name, prefix) in [
        ("/provider-test-coverage", "/provider-test"),
        ("/model-status", "/model-st"),
        ("/subscribe", "/subscr"),
        ("/compact-notifications", "/compact-notifications o"),
        ("/fast-release", "/fast-rel"),
        ("/reasoning", "/reas"),
    ] {
        assert!(!menu.iter().any(|(command, _)| command == name), "{name}");
        assert!(!overlay.contains(name), "{name}");
        assert!(app.command_help(name).is_none(), "{name}");
        app.set_input_for_test(prefix);
        assert!(
            !app.command_suggestions()
                .iter()
                .any(|(command, _)| command.split_whitespace().next() == Some(name)),
            "{prefix}"
        );
    }

    app.set_input_for_test("/hel");
    assert!(app.autocomplete());
    assert_eq!(app.input().trim(), "/help");
}

#[test]
fn fork_hidden_slash_commands_report_unknown_and_do_not_run() {
    let mut app = create_test_app();
    for (input, name) in [
        ("/help /not-a-command", "/not-a-command"),
        ("/subscribe", "/subscribe"),
        ("/cut-release", "/cut-release"),
        ("/compact-notifications on", "/compact-notifications"),
        ("/thinking current", "/thinking"),
        ("/help /subscription", "/subscription"),
    ] {
        app.set_input_for_test(input);
        app.submit_input();
        let message = app.display_messages().last().expect("command response");
        assert_eq!(message.role, "error", "{input}");
        assert_eq!(
            message.content,
            format!("Unknown command '{name}'. Use /help to list commands."),
            "{input}"
        );
        assert!(!app.pending_turn && !app.is_processing, "{input}");
    }

    app.set_input_for_test("/help");
    app.submit_input();
    assert_eq!(app.help_scroll, Some(0));
}

#[test]
fn fork_hidden_slash_commands_reject_typed_model_status_alias() {
    let mut app = create_test_app();
    for ch in "/model-status".chars() {
        app.handle_key(KeyCode::Char(ch), KeyModifiers::empty())
            .unwrap();
    }
    assert_eq!(app.input(), "/model-status");

    app.handle_key(KeyCode::Enter, KeyModifiers::empty())
        .unwrap();
    let message = app.display_messages().last().expect("unknown command");
    assert_eq!(message.role, "error");
    assert_eq!(
        message.content,
        "Unknown command '/model-status'. Use /help to list commands."
    );
    assert!(!app.pending_turn && !app.is_processing);
}

#[test]
fn known_slash_commands_dispatch_locally_without_starting_a_turn() {
    for (input, expected) in [
        ("/help compact", "/compact"),
        ("/help log", "/log"),
        ("/test help", "Usage: /test"),
    ] {
        let mut app = create_test_app();

        assert!(
            super::commands_dispatch::dispatch_local_command(&mut app, input),
            "{input} should be claimed by the local slash-command dispatcher"
        );
        assert!(
            !app.pending_turn && !app.is_processing,
            "{input} must not start an agent turn"
        );
        let message = app
            .display_messages()
            .last()
            .unwrap_or_else(|| panic!("{input} produced no display message"));
        assert_eq!(message.role, "system", "{input}: {message:?}");
        assert!(
            message.content.contains(expected),
            "{input}: expected {expected:?} in {:?}",
            message.content
        );
    }
}

#[test]
fn multiple_known_slash_commands_dispatch_in_order() {
    let mut app = create_test_app();

    assert!(super::commands_dispatch::dispatch_local_command(
        &mut app,
        "/help compact /test help"
    ));

    let messages = app.display_messages();
    assert_eq!(messages.len(), 2, "both slash commands should be handled");
    assert_eq!(messages[0].role, "system");
    assert!(messages[0].content.contains("/compact"));
    assert_eq!(messages[1].role, "system");
    assert!(messages[1].content.contains("Usage: /test"));
    assert!(!app.pending_turn && !app.is_processing);
}

#[test]
fn embedded_known_slash_command_after_whitespace_is_dispatched() {
    let mut app = create_test_app();

    assert!(super::commands_dispatch::dispatch_local_command(
        &mut app,
        "prefix /help"
    ));

    assert_eq!(app.display_messages().len(), 1);
    assert_ne!(app.display_messages()[0].role, "user");
    assert!(!app.pending_turn && !app.is_processing);
}

#[test]
fn embedded_autocomplete_replaces_only_the_active_token() {
    let mut app = create_test_app();
    app.input = "keep this /can and the rest".to_string();
    app.cursor_pos = "keep this /can".len();

    assert!(app.autocomplete());
    assert_eq!(app.input(), "keep this /cancel and the rest");
    assert_eq!(app.cursor_pos, "keep this /cancel".len());
}

#[test]
fn embedded_suggestions_follow_the_cursor_not_the_whole_buffer() {
    let mut app = create_test_app();
    app.input = "prefix /hel suffix".to_string();
    app.cursor_pos = "prefix /hel".len();

    let suggestions = app.get_suggestions_for(&app.input);
    assert!(suggestions.iter().any(|(command, _)| command == "/help"));
}

#[test]
fn quoted_and_code_known_slash_commands_remain_prompt_text() {
    let mut app = create_test_app();
    let prompt = "Explain the literal strings \"/help\", `/test`, and /tmp/shot.png.";
    app.input = prompt.to_string();
    app.cursor_pos = app.input.len();

    app.submit_input();

    assert!(
        app.pending_turn,
        "ordinary text should enter the local turn path"
    );
    assert!(app.is_processing);
    assert!(
        app.display_messages()
            .iter()
            .any(|message| { message.role == "user" && message.content == prompt })
    );
    assert!(matches!(
        app.session.last_message().and_then(|message| message.content.last()),
        Some(crate::message::ContentBlock::Text { text, .. }) if text == prompt
    ));
    assert!(
        app.display_messages()
            .iter()
            .all(|message| message.role != "system" && message.role != "error"),
        "embedded command-looking text must not be dispatched locally"
    );
}

#[test]
fn command_prefix_literals_do_not_match_known_slash_commands() {
    for input in [
        "/helpful",
        "/testimony",
        "/pluginatic",
        "/compactly",
        "https://example.com/help",
        "/tmp/shot.png",
        "`/help`",
        "\"/test\"",
    ] {
        let mut app = create_test_app();

        assert!(
            !super::commands_dispatch::dispatch_local_command(&mut app, input),
            "{input} must not match a built-in command by prefix"
        );
        assert!(
            app.display_messages().is_empty(),
            "unmatched command-shaped text should not produce a built-in response: {input}"
        );
    }
}

#[test]
fn parser_handles_unicode_and_fenced_code_boundaries() {
    let commands = ["/help", "/review"];
    assert_eq!(
        super::slash_command_parser::find_known_commands("élan /help", &commands)
            .into_iter()
            .map(|matched| (matched.start, matched.name_end))
            .collect::<Vec<_>>(),
        vec![(6, 11)]
    );
    assert_eq!(
        super::slash_command_parser::find_known_commands("```\n/help\n``` /review", &commands),
        vec![super::slash_command_parser::Match {
            start: "```\n/help\n``` ".len(),
            name_end: "```\n/help\n``` /review".len(),
        }]
    );
}
