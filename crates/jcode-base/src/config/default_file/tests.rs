use super::*;

/// The shipped template is a hand-maintained string, so a typo in it ships
/// a config file that jcode itself cannot read. Parse it here.
#[test]
fn default_config_template_parses() {
    let template = Config::default_config_file_contents();
    let config =
        toml::from_str::<Config>(&template).expect("the shipped config template must parse");
    assert!(config.tools.codemode);
    assert!(!config.tools.user_response);
    assert_eq!(config.compaction.reactive_threshold, 0.80);
    assert_eq!(config.compaction.reactive_threshold_tokens, Some(400_000));
    assert_eq!(config.compaction.proactive_floor, 0.40);
    assert_eq!(config.compaction.proactive_floor_tokens, 150_000);
    assert!(config.provider.anthropic_reasoning_effort.is_none());
    assert_eq!(config.tools.mcp_tools, McpToolsMode::Auto);
    assert_eq!(config.tools.mcp_tools_token_threshold, 8_000);
    assert_eq!(config.tools.auto_background_timeout_ms, 3_000);
    assert_eq!(config.session.hibernation_idle_secs, 1800);
    assert!(
        config.display.show_thinking,
        "the shipped user config must request model reasoning"
    );
    assert!(
        config.display.debug_socket,
        "the shipped user config must enable the owner-only debug socket"
    );
    assert_eq!(
        config.display.reasoning_display(),
        ReasoningDisplayMode::Full,
        "the shipped user config must keep the full reasoning trace visible"
    );
}

#[test]
fn codemode_defaults_on_and_can_be_disabled() {
    assert!(ToolConfig::default().codemode);
    assert!(FeatureConfig::default().code_mode);
    let off: Config = toml::from_str("[features]\ncode_mode = false\n").unwrap();
    assert!(!off.features.code_mode);
    assert!(off.tools.codemode);
    for contents in ["", "[tools]\n", "[tools]\ncodemode = true\n"] {
        let config: Config = toml::from_str(contents).unwrap();
        assert!(config.tools.codemode);
    }
    let disabled: Config = toml::from_str("[tools]\ncodemode = false\n").unwrap();
    assert!(!disabled.tools.codemode);
    let encoded = toml::to_string(&disabled).unwrap();
    let restored: Config = toml::from_str(&encoded).unwrap();
    assert!(!restored.tools.codemode);
}

#[test]
fn user_response_defaults_off_and_can_be_enabled() {
    assert!(!ToolConfig::default().user_response);
    for contents in ["", "[tools]\n", "[tools]\nuser_response = false\n"] {
        let config: Config = toml::from_str(contents).unwrap();
        assert!(!config.tools.user_response);
    }
    let enabled: Config = toml::from_str("[tools]\nuser_response = true\n").unwrap();
    assert!(enabled.tools.user_response);
    let restored: Config = toml::from_str(&toml::to_string(&enabled).unwrap()).unwrap();
    assert!(restored.tools.user_response);
}

#[test]
fn session_hibernation_config_defaults_and_roundtrips() {
    let legacy: Config = toml::from_str("").unwrap();
    assert_eq!(legacy.session.hibernation_idle_secs, 1800);
    let disabled: Config = toml::from_str("[session]\nhibernation_idle_secs = 0\n").unwrap();
    assert_eq!(disabled.session.hibernation_idle_secs, 0);
    let encoded = toml::to_string(&disabled).unwrap();
    let restored: Config = toml::from_str(&encoded).unwrap();
    assert_eq!(restored.session.hibernation_idle_secs, 0);
    let exit: Config = toml::from_str("[session]\nhibernation_mode = \"exit\"\n").unwrap();
    assert_eq!(
        exit.session.hibernation_mode,
        jcode_config_types::HibernationMode::Exit
    );
}

/// Colors are only discoverable if the template mentions them, since most
/// users read the generated config rather than the docs.
#[test]
fn default_config_template_documents_colors() {
    let template = Config::default_config_file_contents();
    assert!(
        template.contains("[display.colors]"),
        "the template should show how to configure colors"
    );
    assert!(
        template.contains("/colors"),
        "the template should point at the /colors command"
    );
}

/// Uncommenting the documented color example must actually work, which is
/// the thing a user will literally do.
#[test]
fn documented_color_example_is_valid_when_uncommented() {
    let template = Config::default_config_file_contents();
    let start = template
        .find("# [display.colors]")
        .expect("template documents a colors section");
    let example: String = template[start..]
        .lines()
        .take_while(|line| line.starts_with("# ") || line == &"#")
        .map(|line| {
            format!(
                "{}\n",
                line.trim_start_matches("# ").trim_start_matches('#')
            )
        })
        .collect();

    let parsed: Config = toml::from_str(&example).expect("uncommented example must parse");
    assert!(
        !parsed.display.colors.is_empty(),
        "the example should set some colors, got {:?}",
        parsed.display.colors
    );
    for (role, value) in &parsed.display.colors {
        assert!(
            jcode_config_types::DisplayConfig::default()
                .colors
                .is_empty(),
            "colors should default to empty"
        );
        assert_eq!(value.len(), 7, "{role} example should be #rrggbb: {value}");
    }
}
