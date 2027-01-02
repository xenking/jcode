use super::*;

#[test]
fn login_no_browser_flag_parses() {
    let args = Args::try_parse_from(["jcode", "login", "--no-browser"]).unwrap();
    match args.command {
        Some(Command::Login {
            provider,
            account,
            no_browser,
            print_auth_url,
            callback_url,
            auth_code,
            json,
            complete,
            google,
            api_base,
            api_key,
            api_key_env,
            no_validate,
            flow_id,
            cancel,
            device_code,
            from_app,
            region,
        }) => {
            assert!(!from_app);
            assert!(region.is_none());
            assert!(provider.is_none());
            assert!(account.is_none());
            assert!(no_browser);
            assert!(!device_code);
            assert!(!print_auth_url);
            assert!(callback_url.is_none());
            assert!(auth_code.is_none());
            assert!(!json);
            assert!(!complete);
            assert!(google.google_access_tier.is_none());
            assert!(google.google_services.is_none());
            assert!(!google.setup);
            assert!(google.google_client_json.is_none());
            assert!(api_base.is_none());
            assert!(api_key.is_none());
            assert!(api_key_env.is_none());
            assert!(!no_validate);
            assert!(flow_id.is_none());
            assert!(!cancel);
        }
        other => panic!("unexpected command: {:?}", other),
    }

    let args = Args::try_parse_from(["jcode", "login", "--headless"]).unwrap();
    match args.command {
        Some(Command::Login { no_browser, .. }) => assert!(no_browser),
        other => panic!("unexpected command: {:?}", other),
    }
}

#[test]
fn login_accepts_provider_positional() {
    let args = Args::try_parse_from(["jcode", "login", "google"]).unwrap();
    match args.command {
        Some(Command::Login { provider, .. }) => {
            assert_eq!(provider, Some(ProviderChoice::Google));
        }
        other => panic!("unexpected command: {:?}", other),
    }
}

#[test]
fn login_scoped_flow_flags_parse_and_reject_unsafe_ids() {
    for action in ["--print-auth-url", "--complete", "--cancel"] {
        let args = Args::try_parse_from([
            "jcode",
            "login",
            "--provider",
            "openai",
            "--flow-id",
            "aB_09-safe",
            action,
            "--json",
        ])
        .unwrap();
        assert!(
            matches!(args.command, Some(Command::Login { flow_id: Some(id), .. }) if id == "aB_09-safe")
        );
    }
    for id in [
        "", ".", "..", "../other", "a/b", "a\\b", "a b", "a\n", "é", "a.json", "%2f", "x;touch",
    ] {
        assert!(
            Args::try_parse_from(["jcode", "login", "--flow-id", id, "--print-auth-url"]).is_err(),
            "accepted {id:?}"
        );
    }
    assert!(Args::try_parse_from(["jcode", "login", "--flow-id", &"a".repeat(65)]).is_err());
    assert!(Args::try_parse_from(["jcode", "login", "--flow-id", &"a".repeat(64)]).is_ok());
    assert!(Args::try_parse_from(["jcode", "login", "openai", "--cancel"]).is_err());
    for action in ["--print-auth-url", "--complete"] {
        assert!(
            Args::try_parse_from([
                "jcode",
                "login",
                "openai",
                "--flow-id",
                "safe",
                "--cancel",
                action
            ])
            .is_err()
        );
    }
    for input in ["--callback-url", "--auth-code"] {
        assert!(
            Args::try_parse_from([
                "jcode",
                "login",
                "openai",
                "--flow-id",
                "safe",
                "--cancel",
                input,
                "-"
            ])
            .is_err()
        );
        assert!(
            Args::try_parse_from(["jcode", "login", "openai", "--flow-id", "safe", input, "-"])
                .is_ok()
        );
    }
}

#[test]
fn login_openai_compatible_scriptable_flags_parse() {
    let args = Args::try_parse_from([
        "jcode",
        "--provider",
        "openai-compatible",
        "--model",
        "deepseek-v4-flash",
        "login",
        "--api-base",
        "https://api.deepseek.com",
        "--api-key-env",
        "DEEPSEEK_API_KEY",
    ])
    .unwrap();
    assert_eq!(args.provider, ProviderChoice::OpenaiCompatible);
    assert_eq!(args.model.as_deref(), Some("deepseek-v4-flash"));
    match args.command {
        Some(Command::Login {
            api_base,
            api_key_env,
            ..
        }) => {
            assert_eq!(api_base.as_deref(), Some("https://api.deepseek.com"));
            assert_eq!(api_key_env.as_deref(), Some("DEEPSEEK_API_KEY"));
        }
        other => panic!("unexpected command: {:?}", other),
    }
}

#[test]
fn login_openai_compatible_accepts_global_provider_and_model_after_subcommand() {
    let args = Args::try_parse_from([
        "jcode",
        "login",
        "--provider",
        "openai-compatible",
        "--api-base",
        "https://api.deepseek.com",
        "--model",
        "deepseek-v4-flash",
    ])
    .unwrap();

    assert_eq!(args.provider, ProviderChoice::OpenaiCompatible);
    assert_eq!(args.model.as_deref(), Some("deepseek-v4-flash"));
    match args.command {
        Some(Command::Login { api_base, .. }) => {
            assert_eq!(api_base.as_deref(), Some("https://api.deepseek.com"));
        }
        other => panic!("unexpected command: {:?}", other),
    }
}

#[test]
fn login_scriptable_flags_parse() {
    let args = Args::try_parse_from(["jcode", "login", "--print-auth-url", "--json"]).unwrap();
    match args.command {
        Some(Command::Login {
            print_auth_url,
            json,
            callback_url,
            auth_code,
            complete,
            google,
            ..
        }) => {
            assert!(print_auth_url);
            assert!(json);
            assert!(callback_url.is_none());
            assert!(auth_code.is_none());
            assert!(!complete);
            assert!(google.google_access_tier.is_none());
        }
        other => panic!("unexpected command: {:?}", other),
    }

    let args = Args::try_parse_from([
        "jcode",
        "login",
        "--callback-url",
        "http://localhost:1455/auth/callback?code=x&state=y",
    ])
    .unwrap();
    match args.command {
        Some(Command::Login { callback_url, .. }) => {
            assert_eq!(
                callback_url.as_deref(),
                Some("http://localhost:1455/auth/callback?code=x&state=y")
            );
        }
        other => panic!("unexpected command: {:?}", other),
    }

    let args = Args::try_parse_from(["jcode", "login", "--auth-code", "abc123"]).unwrap();
    match args.command {
        Some(Command::Login { auth_code, .. }) => {
            assert_eq!(auth_code.as_deref(), Some("abc123"));
        }
        other => panic!("unexpected command: {:?}", other),
    }

    let args = Args::try_parse_from([
        "jcode",
        "login",
        "--complete",
        "--google-access-tier",
        "readonly",
    ])
    .unwrap();
    match args.command {
        Some(Command::Login {
            complete, google, ..
        }) => {
            assert!(complete);
            assert_eq!(
                google.google_access_tier,
                Some(GoogleAccessTierArg::Readonly)
            );
        }
        other => panic!("unexpected command: {:?}", other),
    }

    let args = Args::try_parse_from([
        "jcode",
        "login",
        "--provider",
        "google",
        "--google-services",
        "gmail,calendar",
        "--setup",
        "--google-client-json",
        "auto",
    ])
    .unwrap();
    match args.command {
        Some(Command::Login { google, .. }) => {
            assert_eq!(google.google_services.as_deref(), Some("gmail,calendar"));
            assert!(google.setup);
            assert_eq!(google.google_client_json.as_deref(), Some("auto"));
        }
        other => panic!("unexpected command: {:?}", other),
    }
}
