//! Express errors name where the problem is: the node path and the
//! line:column in the source the agent wrote.
use jcode_applet_types::compile_express;

fn error(source: &str) -> String {
    compile_express(source).expect_err(source)
}

#[track_caller]
fn assert_says(source: &str, parts: &[&str]) {
    let message = error(source);
    for part in parts {
        assert!(
            message.contains(part),
            "{source}\nexpected {part:?} in: {message}"
        );
    }
}

#[test]
fn separator_faults_name_their_list_position_and_what_was_found() {
    let missing = error(r#"root = Card("T", [Text("a") Text("b")])"#);
    let unclosed = error(r#"root = Card("T", [Text("a")"#);
    assert_ne!(missing, unclosed, "different faults read the same");
    assert_says(
        r#"root = Card("T", [Text("a") Text("b")])"#,
        &[
            "Card children",
            r#"after Text("a")"#,
            "1:29",
            r#"found Text("b")"#,
        ],
    );
    assert_says(
        r#"root = Card("T", [Text("a")"#,
        &[
            "Card children",
            r#"after Text("a")"#,
            "1:28",
            "end of input",
        ],
    );
}

#[test]
fn positions_count_from_the_source_not_a_substring() {
    assert_says(
        r#"root = Card("T", [Progress(zero, "a")])"#,
        &["Card children[0] Progress value", "zero", "1:28"],
    );
    assert_says(
        "root = Stack([\n  Text(\"a\"),\n  Txet(\"b\")\n])",
        &["Stack children[1]", "Txet", "3:3"],
    );
    assert_says(
        r#"root = Text("a\q")"#,
        &["Text text", "invalid escape", "1:16"],
    );
}

#[test]
fn constructor_shape_errors_carry_path_and_position() {
    assert_says(
        r#"root = Card("T", [Progress(0.1, "a", "b", "c")])"#,
        &["Card children[0] Progress", "expects 2", "got 4", "1:19"],
    );
    assert_says(
        r#"root = Tab("a", "A", [])"#,
        &["Tab", "inside Tabs", "1:8"],
    );
    assert_says(
        r#"root = Text("a", {"type":"markdown"})"#,
        &["Text", "\"type\"", "1:18"],
    );
    assert_says(r#"Card("T", [])"#, &["root", "1:1"]);
    assert_says(r#"root = Text("a") extra"#, &["trailing", "1:18", "extra"]);
}

#[test]
fn typed_node_errors_name_index_key_and_position() {
    assert_says(
        r#"root = Card("T", [Text("x"), Select("p", ["a","b"])])"#,
        &["Card children[1] Select", "options[0]", "1:30"],
    );
    assert_says(
        r#"root = Stack([Stack([Stack([Input("x", "y", {"field":{"lable":"typo"}})])])])"#,
        &[
            "Stack children[0] Stack children[0] Stack children[0] Input",
            "field",
            "lable",
            "1:29",
        ],
    );
}

#[test]
fn legacy_macro_arguments_are_named() {
    assert_says(
        r#"root = ReviewChange("Review", 3, "c1")"#,
        &["ReviewChange body", "1:31"],
    );
}
