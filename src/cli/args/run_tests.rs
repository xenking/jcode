use super::*;

#[test]
fn run_json_subcommand_parses() {
    on_cli_parser_stack(check_run_json_subcommand);
}

fn check_run_json_subcommand() {
    let args =
        Args::try_parse_from(["jcode", "run", "--json", "--effort", "high", "hello"]).unwrap();
    match args.command {
        Some(Command::Run {
            json,
            ndjson,
            message,
            effort,
            video,
            ..
        }) => {
            assert_eq!(effort.as_deref(), Some("high"));
            assert!(video.is_empty());
            assert!(json);
            assert!(!ndjson);
            assert_eq!(message.as_deref(), Some("hello"));
        }
        other => panic!("unexpected command: {:?}", other),
    }
}

#[test]
fn run_video_paths_are_repeatable_with_serverless() {
    on_cli_parser_stack(|| {
        let args = Args::try_parse_from([
            "jcode",
            "run",
            "--serverless",
            "--video",
            "before demo.mp4",
            "--video",
            "after.webm",
            "Compare the recordings",
        ])
        .unwrap();
        assert!(args.serverless);
        let Some(Command::Run { message, video, .. }) = args.command else {
            panic!("expected run");
        };
        assert_eq!(message.as_deref(), Some("Compare the recordings"));
        assert_eq!(
            video,
            [
                std::path::Path::new("before demo.mp4"),
                std::path::Path::new("after.webm")
            ]
        );
    });
}

#[test]
fn run_ndjson_subcommand_parses() {
    on_cli_parser_stack(check_run_ndjson_subcommand);
}

fn check_run_ndjson_subcommand() {
    let args = Args::try_parse_from(["jcode", "run", "--ndjson", "hello"]).unwrap();
    match args.command {
        Some(Command::Run {
            json,
            ndjson,
            message,
            effort,
            video,
            ..
        }) => {
            assert_eq!(effort, None);
            assert!(video.is_empty());
            assert!(!json);
            assert!(ndjson);
            assert_eq!(message.as_deref(), Some("hello"));
        }
        other => panic!("unexpected command: {:?}", other),
    }
}

#[test]
fn run_ci_options_parse_with_implicit_or_explicit_stdin() {
    for (args, expected_message) in [
        (vec!["jcode", "run", "-o", "answer", "--ephemeral"], None),
        (
            vec!["jcode", "run", "--output-last-message", "answer", "-"],
            Some("-"),
        ),
    ] {
        match Args::try_parse_from(args).unwrap().command {
            Some(Command::Run {
                message,
                output_last_message,
                ephemeral,
                ..
            }) => {
                assert_eq!(message.as_deref(), expected_message);
                assert_eq!(output_last_message.unwrap(), std::path::Path::new("answer"));
                assert_eq!(ephemeral, expected_message.is_none());
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}

#[test]
fn run_ephemeral_conflicts_with_global_resume() {
    for args in [
        vec!["jcode", "run", "--ephemeral", "--resume", "session-id"],
        vec!["jcode", "--resume", "session-id", "run", "--ephemeral"],
        vec!["jcode", "run", "--resume", "--ephemeral"],
    ] {
        let args = Args::try_parse_from(args).unwrap();
        assert_eq!(
            args.validate_run_options().unwrap_err().to_string(),
            "--resume cannot be used with --ephemeral"
        );
    }
}
