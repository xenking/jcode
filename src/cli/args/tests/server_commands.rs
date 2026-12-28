use super::*;

#[cfg(unix)]
#[test]
fn native_server_stdio_preserves_socket_override() {
    on_cli_parser_stack(check_native_stdio);
}

#[cfg(unix)]
fn check_native_stdio() {
    let args =
        Args::try_parse_from(["jcode", "--socket", "/run/native.sock", "server", "stdio"]).unwrap();
    assert_eq!(args.socket.as_deref(), Some("/run/native.sock"));
    assert!(matches!(
        args.command,
        Some(Command::Server {
            action: ServerCommand::Stdio
        })
    ));
}

#[test]
fn server_start_and_internal_keepalive_parse() {
    on_cli_parser_stack(check_server_start);
}

fn check_server_start() {
    let args = Args::try_parse_from(["jcode", "server", "start", "--json"])
        .expect("server start should parse");
    assert!(matches!(
        args.command,
        Some(Command::Server {
            action: ServerCommand::Start { json: true }
        })
    ));

    let keepalive = Args::try_parse_from(["jcode", "server", "keepalive"])
        .expect("internal server keepalive should parse");
    assert!(matches!(
        keepalive.command,
        Some(Command::Server {
            action: ServerCommand::Keepalive
        })
    ));
}

#[test]
fn server_promote_parses_default_and_explicit_version() {
    on_cli_parser_stack(check_server_promote);
}

fn check_server_promote() {
    let current = Args::try_parse_from(["jcode", "server", "promote", "--json"])
        .expect("server promote should default to current");
    assert!(matches!(
        current.command,
        Some(Command::Server {
            action: ServerCommand::Promote {
                version: None,
                json: true,
            }
        })
    ));

    let explicit = Args::try_parse_from(["jcode", "server", "promote", "abc1234-dirty-deadbeef"])
        .expect("server promote should accept an installed version label");
    assert!(matches!(
        explicit.command,
        Some(Command::Server {
            action: ServerCommand::Promote {
                version: Some(ref version),
                json: false,
            }
        }) if version == "abc1234-dirty-deadbeef"
    ));
}

#[test]
fn retired_server_sharing_commands_are_rejected() {
    on_cli_parser_stack(|| {
        assert!(Args::try_parse_from(["jcode", "server", "share", "--all-chats"]).is_err());
        assert!(Args::try_parse_from(["jcode", "server", "laptop", "enable"]).is_err());
    });
}
