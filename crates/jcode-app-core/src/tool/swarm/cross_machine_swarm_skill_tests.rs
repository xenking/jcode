use crate::skill::{Skill, SkillRegistry, SkillSource};
use crate::tool::CommunicateTool;
use crate::tool::Tool;
use serde_json::Value;
use std::collections::BTreeSet;

fn builtin_skill() -> Skill {
    let _env = crate::storage::lock_test_env();
    let temp = tempfile::tempdir().expect("temp home");
    let previous = jcode_env::var_os("JCODE_HOME");
    crate::env::set_var("JCODE_HOME", temp.path());
    let registry = SkillRegistry::load_global().expect("load skill registry");
    let skill = registry
        .get("cross-machine-swarm")
        .expect("built-in cross-machine-swarm skill")
        .clone();
    match previous {
        Some(value) => crate::env::set_var("JCODE_HOME", value),
        None => crate::env::remove_var("JCODE_HOME"),
    }
    skill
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

fn value_end(span: &str, start: usize) -> usize {
    let bytes = span.as_bytes();
    let Some(&first) = bytes.get(start) else {
        return start;
    };
    match first {
        b'{' | b'[' => {
            let close = if first == b'{' { b'}' } else { b']' };
            let (mut depth, mut quoted, mut escaped) = (0usize, false, false);
            let mut index = start;
            while index < bytes.len() {
                let byte = bytes[index];
                if quoted {
                    if escaped {
                        escaped = false;
                    } else if byte == b'\\' {
                        escaped = true;
                    } else if byte == b'"' {
                        quoted = false;
                    }
                } else if byte == b'"' {
                    quoted = true;
                } else if byte == first {
                    depth += 1;
                } else if byte == close {
                    depth -= 1;
                    if depth == 0 {
                        return index + 1;
                    }
                }
                index += 1;
            }
            bytes.len()
        }
        b'"' => {
            let (mut escaped, mut index) = (false, start + 1);
            while index < bytes.len() {
                let byte = bytes[index];
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    return index + 1;
                }
                index += 1;
            }
            bytes.len()
        }
        _ => {
            let mut index = start;
            while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            index
        }
    }
}

fn assignments(span: &str) -> Vec<(&str, &str)> {
    let bytes = span.as_bytes();
    let mut found = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index].is_ascii_lowercase() || bytes[index] == b'_' {
            let start = index;
            while index < bytes.len()
                && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_')
            {
                index += 1;
            }
            if index < bytes.len() && bytes[index] == b'=' {
                let value_start = index + 1;
                let end = value_end(span, value_start);
                found.push((&span[start..index], &span[value_start..end]));
                index = end;
            }
            continue;
        }
        index += 1;
    }
    found
}

fn check_nested(value: &Value, schema: &Value, path: &str) {
    let Some(object) = value.as_object() else {
        panic!("expected an object for {path}");
    };
    let Some(properties) = schema["properties"].as_object() else {
        panic!("{path} schema has no object properties");
    };
    for (key, child) in object {
        let Some(child_schema) = properties.get(key) else {
            panic!("skill names unknown nested swarm parameter {path}.{key}");
        };
        if child.is_object() {
            check_nested(child, child_schema, &format!("{path}.{key}"));
        }
    }
}

#[test]
fn cross_machine_swarm_description_is_at_most_sixty_words() {
    let skill = builtin_skill();
    let words = skill.description.split_whitespace().count();
    assert!(
        words <= 60,
        "cross-machine-swarm description has {words} words: {}",
        skill.description
    );
}

#[test]
fn cross_machine_swarm_skill_describes_remote_tool_grants() {
    let skill = builtin_skill();
    assert!(
        !skill
            .content
            .contains("tools, exclude_tools, modes and profile need a local placement"),
        "the skill must not say tool grants need a local spawn"
    );
    assert!(
        skill.content.contains("tools=[\"read\",\"bash\"]"),
        "the skill shows the remote tool grant parameter"
    );
    assert!(
        skill
            .content
            .contains("modes and profile need a local placement"),
        "the skill still explains the modes/profile refusal"
    );
}

#[test]
fn cross_machine_swarm_skill_lets_a_hosted_worker_request_more_budget() {
    let skill = builtin_skill();
    assert!(
        !skill
            .content
            .contains("no extension action for a hosted seat"),
        "the skill must not say a hosted worker cannot ask for more"
    );
    assert!(
        skill.content.contains("action=\"request_budget\""),
        "the skill shows the hosted request_budget action"
    );
    assert!(
        skill.content.contains("`name@machine`"),
        "the skill says the coordinator sees the worker address"
    );
    assert!(
        skill.content.contains("grant_budget") && skill.content.contains("deny_budget"),
        "the skill names the coordinator's answer actions"
    );
}

#[test]
fn cross_machine_swarm_skill_names_exist_in_the_swarm_schema() {
    let skill = builtin_skill();
    assert_eq!(skill.name, "cross-machine-swarm");
    assert_eq!(skill.source(), SkillSource::Bundled);
    assert!(skill.is_model_invocable());

    let schema = CommunicateTool::new().parameters_schema();
    let properties = schema["properties"]
        .as_object()
        .expect("swarm schema properties");
    let actions: Vec<&str> = schema["properties"]["action"]["enum"]
        .as_array()
        .expect("swarm action enum")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let mut seen_actions = BTreeSet::new();
    let mut seen_parameters = BTreeSet::new();

    for span in inline_spans(&skill.content) {
        for (key, value) in assignments(span) {
            if key == "action" {
                let action = value
                    .trim()
                    .strip_prefix('"')
                    .and_then(|value| value.strip_suffix('"'))
                    .unwrap_or_else(|| panic!("unquoted action in {span:?}"));
                assert!(
                    actions.contains(&action),
                    "skill names unknown swarm action {action:?}"
                );
                seen_actions.insert(action.to_owned());
                continue;
            }
            let Some(property) = properties.get(key) else {
                panic!("skill names unknown swarm parameter {key:?} in {span:?}");
            };
            seen_parameters.insert(key.to_owned());
            let value = value.trim();
            if value.starts_with('{') {
                let nested: Value = serde_json::from_str(value)
                    .unwrap_or_else(|error| panic!("invalid JSON for {key} in {span:?}: {error}"));
                check_nested(&nested, property, key);
            }
        }
    }

    assert!(!seen_actions.is_empty(), "skill names no swarm actions");
    assert!(
        !seen_parameters.is_empty(),
        "skill names no swarm parameters"
    );
    for required in ["spawn", "message", "await_members", "stop"] {
        assert!(
            seen_actions.contains(required),
            "skill should name swarm action {required:?}; saw {seen_actions:?}"
        );
    }
}
