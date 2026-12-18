use clap::CommandFactory;
use std::collections::BTreeSet;

fn builtin_skill_content() -> String {
    let _env = crate::storage::lock_test_env();
    let temp = tempfile::tempdir().expect("temp home");
    let previous = jcode_env::var_os("JCODE_HOME");
    crate::env::set_var("JCODE_HOME", temp.path());
    let registry = crate::skill::SkillRegistry::load_global().expect("load skill registry");
    let content = registry
        .get("cross-machine-swarm")
        .expect("built-in cross-machine-swarm skill")
        .content
        .clone();
    match previous {
        Some(value) => crate::env::set_var("JCODE_HOME", value),
        None => crate::env::remove_var("JCODE_HOME"),
    }
    content
}

fn inline_spans(content: &str) -> Vec<&str> {
    let mut spans = Vec::new();
    let mut rest = content;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else {
            break;
        };
        let span = &after[..end];
        if !span.is_empty() {
            spans.push(span);
        }
        rest = &after[end + 1..];
    }
    spans
}

#[test]
fn cross_machine_swarm_iroh_commands_and_flags_exist_in_clap() {
    let content = builtin_skill_content();
    let root = super::args::Args::command();
    let iroh = root.find_subcommand("iroh").expect("jcode iroh subcommand");
    let mut seen = BTreeSet::new();
    let mut spans = 0;

    for span in inline_spans(&content) {
        let Some(rest) = span.trim().strip_prefix("jcode iroh ") else {
            continue;
        };
        spans += 1;
        let mut tokens = rest.split_whitespace();
        let subcommand = tokens
            .next()
            .unwrap_or_else(|| panic!("missing iroh subcommand in {span:?}"));
        assert!(
            !subcommand.starts_with('-'),
            "expected an iroh subcommand, got {subcommand:?} in {span:?}"
        );
        let command = iroh
            .find_subcommand(subcommand)
            .unwrap_or_else(|| panic!("skill names unknown iroh subcommand {subcommand:?}"));
        seen.insert(subcommand.to_owned());
        for token in tokens {
            let Some(flag) = token.strip_prefix("--") else {
                continue;
            };
            let flag = flag.split('=').next().unwrap_or(flag);
            assert!(!flag.is_empty(), "empty flag in {span:?}");
            assert!(
                command
                    .get_arguments()
                    .any(|argument| argument.get_long() == Some(flag)),
                "skill names unknown flag --{flag} for jcode iroh {subcommand}"
            );
        }
    }

    assert!(spans > 0, "skill names no jcode iroh commands");
    assert!(seen.contains("offers"), "skill should name iroh offers");
    assert!(seen.contains("enroll"), "skill should name iroh enroll");
    assert!(seen.contains("identity"), "skill should name iroh identity");
}
