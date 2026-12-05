use jcode_applet_types::compile_express;
use serde_json::{Value, json};

fn main() {
    let cases = [
        (
            "GreetingButton",
            "English",
            "Show a greeting button for Ada",
            ["Say hello", "greet", "Ada"],
        ),
        (
            "GreetingButton",
            "Japanese",
            "Ada に挨拶するボタンを表示",
            ["挨拶する", "greet", "エイダ"],
        ),
        (
            "ReviewChange",
            "English",
            "Show the change for review",
            ["Review patch", "Update the login screen", "change42"],
        ),
        (
            "ReviewChange",
            "Japanese",
            "レビュー用の変更を表示",
            ["修正を確認", "ログイン画面を更新", "change42"],
        ),
    ];
    let mut rows: Vec<Value> = cases
        .into_iter()
        .map(|(name, language, intent, args)| {
            let literals = args.map(|arg| serde_json::to_string(arg).unwrap());
            let source = format!(
                "root = {name}({},{},{})",
                literals[0], literals[1], literals[2]
            );
            let view = compile_express(&source).expect("fixture must compile");
            json!({
                "macro": name,
                "language": language,
                "express": {"action":"mount", "intent": intent, "express": source},
                "native": {"action":"mount", "intent": intent, "view": view},
            })
        })
        .collect();
    let compact_cases = [
        (
            "Index status",
            "Show index status and let the owner refresh",
            r#"root=Card("Index status",[Stack([Text("Indexing"),Chip("Ready")]),Input("note","Optional note",{"key":"note"}),Button("Refresh status","status.refresh",{"key":"refresh"})])"#,
            json!({"type":"card","title":"Index status","children":[
                {"type":"stack","children":[{"type":"text","text":"Indexing"},{"type":"chip","label":"Ready"}]},
                {"type":"input","bind":"note","placeholder":"Optional note","key":"note"},
                {"type":"button","label":"Refresh status","key":"refresh","on_press":{"action":"status.refresh"}}
            ]}),
        ),
        (
            "Deployment checks",
            "Show deployment checks",
            r#"root=Card("Deployment checks",[Text("Production"),Progress(0.75,"3 of 4 jobs"),List([ListItem("Database",{"badges":["Ready"]}),ListItem("Workers",{"badges":["Running"]})])])"#,
            json!({"type":"card","title":"Deployment checks","children":[
                {"type":"text","text":"Production"},
                {"type":"progress","value":0.75,"label":"3 of 4 jobs"},
                {"type":"list","children":[{"type":"list_item","title":"Database","badges":["Ready"]},{"type":"list_item","title":"Workers","badges":["Running"]}]}
            ]}),
        ),
        (
            "Subscription settings",
            "Collect notification and digest preferences",
            r#"root=Card("Subscription settings",[Toggle("Notify","notify"),Select("digest",[{"value":"daily","label":"Daily"},{"value":"weekly","label":"Weekly"}]),Button("Save","settings.save")])"#,
            json!({"type":"card","title":"Subscription settings","children":[
                {"type":"toggle","label":"Notify","bind":"notify"},
                {"type":"select","bind":"digest","options":[{"value":"daily","label":"Daily"},{"value":"weekly","label":"Weekly"}]},
                {"type":"button","label":"Save","on_press":{"action":"settings.save"}}
            ]}),
        ),
    ];
    for (name, intent, source, view) in compact_cases {
        assert_eq!(
            compile_express(source).expect("fixture compiles"),
            serde_json::from_value::<jcode_applet_types::View>(view.clone())
                .expect("fixture decodes")
        );
        rows.push(json!({
            "macro": name,
            "language": "English",
            "express": {"action":"mount", "intent": intent, "express": source},
            "native": {"action":"mount", "intent": intent, "view": view},
        }));
    }
    println!("{}", serde_json::to_string(&rows).unwrap());
}
