use jcode_applet_types::{NodeKind, compile_express, view::ButtonVariant};
use serde_json::json;

#[test]
fn express_form_preserves_number_defaults_and_rejects_bad_submissions() {
    use jcode_applet_types::form::{fields, validate_values};
    let node = compile_express(r#"root = Form([
        {"type":"input","bind":"count","field":{"label":"Count","mode":"number","required":true,"default":3,"max":5}},
        {"type":"toggle","bind":"notify","field":{"label":"Notify"}}
    ])"#).unwrap();
    let wire = serde_json::to_value(node).unwrap();
    let node = serde_json::from_value(wire).unwrap();
    let fields = fields(&node).unwrap();
    assert_eq!(fields[0].initial(), Some(json!(3)));
    assert_eq!(fields[1].initial(), Some(json!(false)));
    for bad in [json!(6), json!("3"), json!([3])] {
        assert_eq!(
            validate_values(&fields, [("count".into(), bad)].into())
                .unwrap_err()
                .field_id,
            "count"
        );
    }
    let valid = [("count".into(), json!(3)), ("notify".into(), json!(false))].into();
    assert_eq!(validate_values(&fields, valid).unwrap()["notify"], false);
}

#[test]
fn review_change_produces_keyed_native_controls() {
    let view =
        compile_express(r#"root = ReviewChange("Review patch", "src/ui.rs", "change42")"#).unwrap();
    let NodeKind::Card { title, children } = &view.kind else {
        panic!("expected card")
    };
    assert_eq!(title.as_deref(), Some("Review patch"));
    assert!(view.key.is_some());
    assert!(children.iter().all(|node| node.key.is_some()));
    assert!(
        children
            .iter()
            .any(|n| matches!(&n.kind, NodeKind::Text { text, .. } if text == "src/ui.rs"))
    );
    assert!(
        children
            .iter()
            .any(|n| matches!(&n.kind, NodeKind::Input { bind, .. } if bind == "note"))
    );
    for (label, variant, action) in [
        ("Approve", ButtonVariant::Primary, "review.approve"),
        (
            "Request changes",
            ButtonVariant::Secondary,
            "review.request_changes",
        ),
    ] {
        assert!(children.iter().any(|n| matches!(&n.kind, NodeKind::Button { label: l, variant: v, on_press, .. } if l == label && *v == variant && on_press.action == action && on_press.args == json!({"change_id":"change42"}))));
    }
}

#[test]
fn greeting_uses_custom_action_and_json_strings() {
    let view =
        compile_express(r#" root = GreetingButton("Say \"hello\"", "greet", "w\u006frld") "#)
            .unwrap();
    assert!(view.key.is_some());
    assert!(
        matches!(view.kind, NodeKind::Button { label, on_press, .. } if label == "Say \"hello\"" && on_press.action == "greet" && on_press.args == json!({"recipient":"world"}))
    );
}

#[test]
fn task_table_binds_only_to_the_owning_session() {
    let source = r#"root = TaskTable("タスク")"#;
    let node = compile_express(source).unwrap();
    assert!(matches!(&node.kind, NodeKind::SessionTasks { title } if title == "タスク"));
    let wire = serde_json::to_value(&node).unwrap();
    assert_eq!(wire["type"], "session_tasks");
    assert!(wire.get("rows").is_none());
    assert_eq!(
        serde_json::from_value::<jcode_applet_types::View>(wire).unwrap(),
        node
    );
    assert!(jcode_applet_types::express::catalog().contains("TaskTable(title)"));
    for bad in [
        r#"root = TaskTable()"#,
        r#"root = TaskTable("x","foreign-session")"#,
        r#"root = TaskTable(fetch())"#,
    ] {
        assert!(compile_express(bad).is_err());
    }
}

#[test]
fn rejects_unsupported_or_unsafe_programs() {
    for source in [
        r#"root = GreetingButton("x", "host.open_url", "y")"#,
        r#"root = GreetingButton("x", "bad name", "y")"#,
        r#"root = GreetingButton("x", "foo..bar", "y")"#,
        r#"root = GreetingButton("x", "greet", other)"#,
        r#"root = GreetingButton("x", "greet", "y"); root = Evil()"#,
        r#"root = Unknown("x")"#,
        r#"other = GreetingButton("x", "greet", "y")"#,
        r#"root = GreetingButton("x", "greet", "y", "z")"#,
        r#"root = GreetingButton("x", "greet", "unterminated)"#,
    ] {
        assert!(compile_express(source).is_err(), "accepted {source}");
    }
    assert!(compile_express(&" ".repeat(65_537)).is_err());
}

#[test]
fn advertised_legacy_macros_compile() {
    let catalog = jcode_applet_types::express::catalog();
    for (signature, source) in [
        ("Form(nodes)", r#"Form([])"#),
        (
            "ReviewChange(title, body, change_id)",
            r#"ReviewChange("x","y","z")"#,
        ),
        (
            "GreetingButton(label, event, recipient)",
            r#"GreetingButton("x","y","z")"#,
        ),
    ] {
        assert!(catalog.contains(signature));
        let view = compile_express(&format!("root = {source}")).unwrap();
        assert_eq!(view.key.as_deref(), Some("root"));
    }
}

#[test]
fn the_tool_description_teaches_when_and_how() {
    let hint = jcode_applet_types::express::TOOL_HINT;
    for trigger in ["choice", "form", "progress", "express", "action=catalog"] {
        assert!(hint.contains(trigger), "{trigger} missing from {hint}");
    }
    let example = hint
        .split_once("root = ")
        .and_then(|(_, rest)| rest.split_once("; "))
        .map(|(call, _)| format!("root = {call}"))
        .expect("an Express example");
    jcode_applet_types::compile_express(&example).expect("the advertised example compiles");
}
