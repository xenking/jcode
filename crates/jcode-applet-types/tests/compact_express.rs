use jcode_applet_types::compile_express;
use serde_json::json;

#[test]
fn catalog_constructors_cover_each_supported_view_type() {
    use jcode_applet_types::view::KNOWN_TYPES;
    let catalog = jcode_applet_types::express::catalog();
    let fixtures = [
        ("stack", r#"Stack([])"#),
        ("grid", r#"Grid([])"#),
        ("scroll", r#"Scroll([])"#),
        ("card", r#"Card("c", [])"#),
        ("tabs", r#"Tabs("t", [Tab("a", "A", [])])"#),
        ("spacer", r#"Spacer()"#),
        ("divider", r#"Divider()"#),
        ("text", r#"Text("t")"#),
        ("markdown", r#"Markdown("m")"#),
        ("code", r#"Code("c", {"language":"rust"})"#),
        ("image", r#"Image({"asset":"photo"}, "Photo")"#),
        ("icon", r#"Icon("check")"#),
        (
            "key_value",
            r#"KeyValue([{"key":"Priority","value":"High"}])"#,
        ),
        ("session_tasks", r#"TaskTable("Tasks")"#),
        ("table", r#"Table(["Column"], [["Value"]])"#),
        ("progress", r#"Progress(0.5, "Halfway")"#),
        ("empty", r#"Empty("Nothing yet")"#),
        ("error", r#"Error("Try again")"#),
        ("button", r#"Button("Go", "go")"#),
        ("chip", r#"Chip("Ready")"#),
        ("toggle", r#"Toggle("Notify", "notify")"#),
        ("input", r#"Input("note", "Add a note")"#),
        ("select", r#"Select("env", [{"value":"a","label":"A"}])"#),
        ("list", r#"List([ListItem("Ada")])"#),
        ("list_item", r#"ListItem("Ada")"#),
        ("html", r#"Html("<p>Native applet escape hatch</p>", 100)"#),
    ];
    let mut checked = std::collections::BTreeSet::new();
    for (tag, source) in fixtures {
        let name = source.split_once('(').unwrap().0;
        assert!(
            catalog.contains(&format!("{name}(")),
            "{name} not documented"
        );
        let view = compile_express(&format!("root = {source}"))
            .unwrap_or_else(|error| panic!("{source}: {error}"));
        assert_eq!(serde_json::to_value(view).unwrap()["type"], tag);
        checked.insert(tag);
    }
    assert_eq!(checked, KNOWN_TYPES.iter().copied().collect());
    assert!(catalog.contains("Tab(id, label, children)"));
}

#[test]
fn compact_tree_preserves_native_shape_and_properties() {
    let view = compile_express(
        r#"root = Card("Progress", [
            Stack([Text("Indexing"), Progress(0.5, "Halfway")], {"direction":"horizontal"}),
            Input("note", "Optional note", {"key":"note", "field":{"label":"Note","required":true}}),
            Button("Refresh", "status.refresh", {"key":"refresh"})
        ])"#,
    ).unwrap();
    let wire = serde_json::to_value(&view).unwrap();
    assert_eq!(wire["type"], "card");
    assert_eq!(wire["children"][0]["children"][1]["value"], 0.5);
    assert_eq!(wire["children"][0]["direction"], "horizontal");
    assert_eq!(wire["children"][1]["key"], "note");
    assert_eq!(wire["children"][1]["field"]["required"], true);
    assert_eq!(wire["children"][2]["on_press"]["action"], "status.refresh");
}

#[test]
fn compact_tree_limits_fail_before_decoding_the_view() {
    for (source, error) in [
        (
            "root = Stack([Unknown()])".into(),
            "unknown Express constructor",
        ),
        (
            format!(
                "root = {}Text(\"x\"){}",
                "Stack([".repeat(24),
                "])".repeat(24)
            ),
            "depth",
        ),
        (
            format!("root = Stack([{}Spacer()])", "Spacer(),".repeat(4_999)),
            "node count",
        ),
        (format!("root = Text(\"{}\")", "x".repeat(65_536)), "64 KiB"),
    ] {
        let problem = compile_express(&source).unwrap_err();
        assert!(problem.contains(error), "expected {error}, got {problem}");
    }
}

#[test]
fn compact_tree_preserves_tabs_and_nested_leading_visuals() {
    let view = compile_express(
        r#"root = Tabs("selected", [
            Tab("results", "Results", [
                List([ListItem("Ada", {"leading":Icon("user"), "badges":["New"]})])
            ])
        ])"#,
    )
    .unwrap();
    assert_eq!(view.children()[0].children()[0].children().len(), 1);
    let wire = serde_json::to_value(view).unwrap();
    let row = &wire["tabs"][0]["children"][0]["children"][0];
    assert_eq!(row["leading"]["type"], "icon");
    assert_eq!(row["badges"], json!(["New"]));
}
