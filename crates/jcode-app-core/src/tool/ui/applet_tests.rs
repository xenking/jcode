#![allow(clippy::await_holding_lock)]
use super::*;
use std::sync::Arc;

fn context(session: &str, call: &str) -> ToolContext {
    ToolContext {
        session_id: session.into(),
        message_id: "msg".into(),
        tool_call_id: call.into(),
        working_dir: None,
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: crate::tool::ToolExecutionMode::Direct,
    }
}

struct Home(
    Option<std::ffi::OsString>,
    #[allow(dead_code)] tempfile::TempDir,
);
impl Drop for Home {
    fn drop(&mut self) {
        match &self.0 {
            Some(v) => crate::env::set_var("JCODE_HOME", v),
            None => crate::env::remove_var("JCODE_HOME"),
        }
    }
}
fn temp_home() -> Home {
    let temp = tempfile::tempdir().unwrap();
    let old = jcode_env::var_os("JCODE_HOME");
    crate::env::set_var("JCODE_HOME", temp.path());
    Home(old, temp)
}

#[test]
fn ids_are_slugs_with_hex() {
    let id = generate_instance_id("Sales Chart!");
    assert!(id.starts_with("sales-chart-"), "{id}");
    assert_eq!(id.len(), "sales-chart-".len() + 4);
    assert!(generate_instance_id("!!").starts_with("applet-"));
}

#[tokio::test]
async fn applet_requires_a_live_desktop_in_its_session() {
    let registry = crate::tool::Registry::empty();
    registry
        .register("applet".into(), Arc::new(AppletTool::new()))
        .await;
    let session = "applet-capability-test";
    let execute = |session| {
        registry.execute(
            "functions.applet",
            json!({"action":"list"}),
            context(session, "applet-check"),
        )
    };
    let _other = crate::tool::interactive::attach_desktop("applet-other-session");
    assert!(
        execute(session)
            .await
            .unwrap_err()
            .to_string()
            .contains("no Desktop client attached")
    );
    let desktop = crate::tool::interactive::attach_desktop(session);
    execute(session).await.unwrap();
    drop(desktop);
    assert!(
        execute(session)
            .await
            .unwrap_err()
            .to_string()
            .contains("no Desktop client attached")
    );
}

#[tokio::test]
async fn the_catalog_needs_no_desktop() {
    let output = AppletTool::new()
        .execute(
            json!({"action":"catalog"}),
            context("applet-catalog-without-desktop", "catalog"),
        )
        .await
        .expect("catalog without a Desktop client")
        .output;
    for constructor in [
        "Card(title, children)",
        "Select(bind, options)",
        "ReviewChange",
    ] {
        assert!(output.contains(constructor), "{constructor} missing");
    }
}

#[tokio::test]
async fn mount_patch_wait_and_close() {
    let _guard = crate::storage::lock_test_env();
    let _home = temp_home();
    let tool = AppletTool::new();
    let _desktop = crate::tool::interactive::attach_desktop("s1");

    let out = tool
        .execute(
            json!({"title":"Pick","view":{"type":"button","label":"Go","on_press":{"action":"go"}}}),
            context("s1", "call-1"),
        )
        .await
        .unwrap();
    assert!(out.output.contains("revision 1"), "{}", out.output);
    let snap = crate::applets::snapshot_for_session("s1").unwrap();
    let inst = &snap.instances[0];
    assert!(inst.id.starts_with("pick-"));
    assert_eq!(
        inst.placement,
        Placement::Inline {
            session_id: "s1".into(),
            anchor: Anchor::ToolCall {
                call_id: "call-1".into()
            }
        }
    );
    let id = inst.id.clone();

    // Invalid views are rejected without changing anything.
    let err = tool
        .execute(
            json!({"action":"update","instance":id,"view":{"type":"image","source":{"path":"/etc/x"},"alt":"x"}}),
            context("s1", "call-2"),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("invalid"), "{err}");

    tool.execute(
        json!({"action":"patch","instance":id,"ops":[{"op":"replace","path":"/title","value":"P2"}]}),
        context("s1", "call-3"),
    )
    .await
    .unwrap();
    assert_eq!(
        crate::applets::snapshot_for_session("s1")
            .unwrap()
            .instances[0]
            .document
            .title,
        "P2"
    );

    let wid = id.clone();
    let waiter = tokio::spawn(async move {
        AppletTool::new()
            .execute(
                json!({"action":"update","instance":wid,"wait":true,"placement":"panel"}),
                context("s1", "call-4"),
            )
            .await
            .unwrap()
    });
    let mut delivered = false;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        if crate::applets::owner_wait_for_call("s1", "call-4")
            .unwrap()
            .is_some()
        {
            let (_, route) = crate::applets::record_action("s1", &id, json!({}), |_, _| {
                "[applet action] go".into()
            })
            .unwrap();
            assert!(matches!(route, crate::applets::ActionRoute::OwnerWait));
            wake_owner_waits();
            delivered = true;
            break;
        }
    }
    assert!(delivered);
    assert!(waiter.await.unwrap().output.contains("[applet action] go"));

    tool.execute(json!({"action":"close","instance":id}), context("s1", "c"))
        .await
        .unwrap();
    assert!(
        crate::applets::snapshot_for_session("s1")
            .unwrap()
            .instances
            .is_empty()
    );
}

fn spawned_by(worker: &str, ancestors: &[&str], label: &str) {
    let ancestors: Vec<String> = ancestors.iter().map(|s| (*s).to_owned()).collect();
    let label = label.to_owned();
    crate::tool::interactive::set_spawn_chain(
        worker,
        Arc::new(move |_| {
            let info = crate::tool::interactive::SpawnInfo {
                ancestors: ancestors.clone(),
                label: Some(label.clone()),
            };
            Box::pin(async move { info })
        }),
    );
}

/// A headless worker's card is shown in the Desktop attached to its swarm
/// root, named for the worker, and the owner's click returns to the worker's
/// waiting call once.
#[tokio::test]
async fn a_workers_card_is_shown_on_the_root_desktop_and_answers_the_worker() {
    let _guard = crate::storage::lock_test_env();
    let _home = temp_home();
    let (root, worker, nested) = ("fwd-root-s", "fwd-worker-s", "fwd-nested-s");
    spawned_by(worker, &[root], "review lane");
    spawned_by(nested, &[worker, root], "root > review lane > deep");
    let mount = |session: &'static str, call: &'static str| async move {
        AppletTool::new()
            .execute(
                json!({"instance":"pick","title":"Pick","wait":true,"timeout_seconds":30,
                       "express":"root = Card(\"Pick\", [Button(\"Go\", \"go\")])"}),
                context(session, call),
            )
            .await
    };
    let refused = mount(worker, "w-call-0").await.unwrap_err().to_string();
    assert!(refused.contains("no Desktop client attached"), "{refused}");

    let _desktop = crate::tool::interactive::attach_desktop(root);
    for (session, call) in [(worker, "w-call-1"), (nested, "n-call-1")] {
        let waiter = tokio::spawn(mount(session, call));
        let shown_id = crate::applets::Home {
            shown_in: root,
            requester: session,
        }
        .shown_id("pick");
        let mut delivered = 0;
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            if crate::applets::owner_wait_for_call(session, call)
                .unwrap()
                .is_some_and(|(_, wait)| matches!(wait.outcome, OwnerWaitOutcome::Pending))
            {
                for _ in 0..2 {
                    let (_, route) =
                        crate::applets::record_action(root, &shown_id, json!({}), |_, local| {
                            format!("[applet action] {local} go")
                        })
                        .unwrap();
                    assert!(matches!(route, crate::applets::ActionRoute::OwnerWait));
                    delivered += 1;
                }
                wake_owner_waits();
                break;
            }
        }
        assert_eq!(delivered, 2, "{session} never waited");
        let output = waiter.await.unwrap().unwrap().output;
        assert_eq!(
            output.matches("[applet action] pick go").count(),
            1,
            "{output}"
        );
        let root_view = crate::applets::snapshot_for_session(root).unwrap();
        let card = root_view.get(&shown_id).expect("card shown on the root");
        assert!(
            card.document.title.starts_with("Worker \""),
            "{}",
            card.document.title
        );
        assert_eq!(
            root_view.requesters.get(&shown_id).map(String::as_str),
            Some(session)
        );
        assert!(matches!(
            &card.placement,
            Placement::Inline { session_id, anchor: Anchor::End } if session_id == root
        ));
        assert!(
            crate::applets::snapshot_for_session(session)
                .unwrap()
                .instances
                .is_empty()
        );
    }
    let titles: Vec<String> = crate::applets::snapshot_for_session(root)
        .unwrap()
        .instances
        .iter()
        .map(|i| i.document.title.clone())
        .collect();
    assert_eq!(
        titles,
        [
            "Worker \"review lane\": Pick",
            "Worker \"root > review lane > deep\": Pick"
        ]
    );

    // Opening the worker in Desktop must not change where its old card lives.
    let _worker_desktop = crate::tool::interactive::attach_desktop(worker);
    AppletTool::new()
        .execute(
            json!({"instance":"local","express":"root = Text(\"local\")"}),
            context(worker, "w-local"),
        )
        .await
        .unwrap();
    let listed = AppletTool::new()
        .execute(json!({"action":"list"}), context(worker, "w-list"))
        .await
        .unwrap()
        .output;
    assert!(listed.contains("`pick` rev 1"), "{listed}");
    assert!(listed.contains("`local` rev 1"), "{listed}");
    AppletTool::new()
        .execute(
            json!({"action":"update","instance":"pick","express":"root = Text(\"done\")"}),
            context(worker, "w-call-2"),
        )
        .await
        .unwrap();
    let shown_id = crate::applets::Home {
        shown_in: root,
        requester: worker,
    }
    .shown_id("pick");
    let card = crate::applets::snapshot_for_session(root).unwrap();
    assert_eq!(card.get(&shown_id).unwrap().document.revision, 2);
    assert_eq!(card.instances.len(), 2);
    assert!(
        AppletTool::new()
            .execute(
                json!({"action":"close","instance":shown_id}),
                context(root, "r-close")
            )
            .await
            .is_err()
    );
    let tool = AppletTool::new();
    tool.execute(
        json!({"action":"patch","instance":"pick","ops":[]}),
        context(worker, "w-patch"),
    )
    .await
    .unwrap();
    tool.execute(
        json!({"action":"move","instance":"pick","placement":"sidebar"}),
        context(worker, "w-move"),
    )
    .await
    .unwrap();
    assert_eq!(
        crate::applets::snapshot_for_session(root)
            .unwrap()
            .get(&shown_id)
            .unwrap()
            .placement,
        Placement::Sidebar
    );
    tool.execute(
        json!({"action":"close","instance":"pick"}),
        context(worker, "w-close"),
    )
    .await
    .unwrap();
    assert!(
        crate::applets::snapshot_for_session(root)
            .unwrap()
            .get(&shown_id)
            .is_none()
    );
    assert!(
        crate::applets::snapshot_for_session(worker)
            .unwrap()
            .get("local")
            .is_some()
    );
}

#[tokio::test]
async fn express_mount_update_and_wait_through_registry() {
    let _guard = crate::storage::lock_test_env();
    let _home = temp_home();
    let registry = std::sync::Arc::new(crate::tool::Registry::empty());
    registry
        .register("applet".into(), Arc::new(AppletTool::new()))
        .await;
    let _desktop = crate::tool::interactive::attach_desktop("express-session");
    let definition = registry
        .definitions(None)
        .await
        .into_iter()
        .find(|definition| definition.name == "applet")
        .unwrap();
    assert!(definition.description.contains("action=catalog"));
    assert!(!definition.description.contains("ReviewChange"));
    let catalog = registry
        .execute(
            "applet",
            json!({"action":"catalog"}),
            context("express-session", "catalog"),
        )
        .await
        .unwrap();
    assert!(
        catalog
            .output
            .contains("ReviewChange(title, body, change_id)")
    );
    let mount = registry
        .execute(
            "functions.applet",
            json!({
                "instance":"express-test", "title":"Review", "state":{"answer":"yes"},
                "express":"root = ReviewChange(\"Review patch\", \"src/ui.rs\", \"change42\")"
            }),
            context("express-session", "mount"),
        )
        .await
        .unwrap();
    assert!(mount.output.contains("revision 1"));
    let before = crate::applets::snapshot_for_session("express-session").unwrap();
    let original = before.get("express-test").unwrap();
    assert_eq!(original.document.state, json!({"answer":"yes"}));
    for args in [
        json!({"action":"update","instance":"express-test","view":{"type":"text","text":"x"},"express":"root = Invalid()"}),
        json!({"action":"update","instance":"express-test","express":"not valid express"}),
        json!({"action":"patch","instance":"express-test","express":"root = Invalid()","ops":[]}),
    ] {
        assert!(
            registry
                .execute("applet", args, context("express-session", "bad"))
                .await
                .is_err()
        );
        assert_eq!(
            crate::applets::snapshot_for_session("express-session")
                .unwrap()
                .get("express-test")
                .unwrap()
                .document
                .revision,
            1
        );
    }
    let waiter_registry = registry.clone();
    let waiter = tokio::spawn(async move {
        let mut ctx = context("express-session", "update");
        ctx.execution_mode = crate::tool::ToolExecutionMode::AgentTurn;
        crate::agent::execute_callback_tool_for_test(
            waiter_registry.as_ref().clone(),
            "functions.applet".into(),
            json!({
                "action":"update", "instance":"express-test", "wait":true,
                "express":"root = GreetingButton(\"Go\", \"go\", \"Ada\")"
            }),
            ctx,
            Duration::ZERO,
        )
        .await
        .unwrap()
    });
    let mut delivered = false;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let snapshot = crate::applets::snapshot_for_session("express-session").unwrap();
        let doc = &snapshot.get("express-test").unwrap().document;
        if doc.revision == 2 {
            assert_eq!(doc.state, json!({"answer":"yes"}));
            let actions = doc.view.actions();
            assert_eq!(actions.len(), 1);
            assert_eq!(actions[0].action, "go");
            assert_eq!(actions[0].args, json!({"recipient":"Ada"}));
            let action = actions[0].clone();
            let key = doc.view.key.clone();
            let (_, route) = crate::applets::record_action(
                "express-session",
                "express-test",
                json!({"answer":"changed"}),
                |updated, _| {
                    format_action_message(
                        "express-test",
                        &updated.document.title,
                        &action,
                        &updated.document.state,
                        key.as_deref(),
                    )
                },
            )
            .unwrap();
            assert!(matches!(route, crate::applets::ActionRoute::OwnerWait));
            wake_owner_waits();
            delivered = true;
            break;
        }
    }
    assert!(delivered);
    let output = waiter.await.unwrap().output;
    assert!(
        output.contains("revision 2") && output.contains("`go`") && output.contains("changed"),
        "{output}"
    );
    let input = json!({"action":"update", "wait":true});
    let (_, route) =
        crate::applets::record_action("express-session", "express-test", json!({}), |_, _| {
            "clicked again".into()
        })
        .unwrap();
    assert!(matches!(route, crate::applets::ActionRoute::Notify { .. }));
    assert!(awaits_owner_input("functions.applet", &input));
}

#[test]
fn action_message_is_compact() {
    let msg = format_action_message(
        "chart-3f2a",
        "Title",
        &jcode_applet_types::Action {
            action: "select".into(),
            args: json!({"id":2}),
        },
        &json!({"q":"x"}),
        None,
    );
    assert_eq!(
        msg,
        "[applet action] instance `chart-3f2a` (\"Title\"): `select` args {\"id\":2}\nstate: {\"q\":\"x\"}"
    );
}

#[tokio::test]
async fn documented_shapes_validate() {
    let tool = AppletTool::new();
    let _desktop = crate::tool::interactive::attach_desktop("catalog-session");
    assert!(tool.description().contains("action=catalog"));
    assert!(!tool.description().contains("host.send_prompt"));
    let response = tool
        .execute(
            json!({"action":"catalog"}),
            context("catalog-session", "help"),
        )
        .await
        .unwrap();
    let description = response.output;
    assert!(description.contains("ReviewChange"));
    assert!(description.contains("GreetingButton"));
    assert!(description.contains("select{bind,options:[{value,label}]}"));
    assert!(description.contains("host.send_prompt{prompt}"));
    assert!(description.contains("table{columns:[string],rows:[[string]]}"));
    let view = json!({"type":"stack","children":[
        {"type":"select","bind":"env","options":[{"value":"a","label":"A"}]},
        {"type":"tabs","bind":"t","tabs":[{"id":"x","label":"X","children":[]}]},
        {"type":"key_value","rows":[{"key":"k","value":"v"}]},
        {"type":"button","label":"Go","variant":"danger","on_press":{"action":"host.send_prompt","args":{"prompt":"hi"}}},
        {"type":"toggle","label":"T","bind":"on"},
        {"type":"input","bind":"q","placeholder":"p","multiline":true},
        {"type":"list","children":[{"type":"list_item","title":"a","subtitle":"b","meta":"c","badges":["d"],"on_press":{"action":"open"}}]},
        {"type":"progress","value":0.5,"label":"half"},
        {"type":"text","text":"t","style":"caption","tone":"dim","max_lines":2},
        {"type":"table","columns":["Name","Email"],"rows":[["Ada","ada@example.com"]]}
    ]});
    let document: jcode_applet_types::Document =
        serde_json::from_value(json!({"revision":1,"title":"T","state":{"env":"a"},"view":view}))
            .expect("documented shapes deserialize");
    jcode_applet_types::validate_document(
        &document,
        &jcode_applet_types::agent::manifest(),
        &Default::default(),
    )
    .expect("documented shapes validate");
}

#[tokio::test]
async fn express_and_typed_view_share_placement_and_action_policy() {
    let _guard = crate::storage::lock_test_env();
    let _home = temp_home();
    let _desktop = crate::tool::interactive::attach_desktop("applet-express-policy");
    let tool = AppletTool::new();
    let context = || context("applet-express-policy", "call-express");
    for mut input in [
        json!({"express":r#"root = Card("Status", [Text("Indexing")])"#}),
        json!({"view":{"type":"card","title":"Status","children":[{"type":"text","text":"Indexing"}]}}),
    ] {
        input["placement"] = json!({"kind":"inline","session_id":"other-session","anchor":{"kind":"after_message","message_id":"foreign"}});
        let error = tool.execute(input, context()).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("must belong to the current session")
        );
    }
    for input in [
        json!({"express":r#"root = Button("Read", "host.open_file")"#}),
        json!({"view":{"type":"button","label":"Read","on_press":{"action":"host.open_file"}}}),
    ] {
        let error = tool.execute(input, context()).await.unwrap_err();
        assert!(
            error.to_string().contains("MissingCapability(ReadFiles)"),
            "{error}"
        );
    }
    assert!(
        crate::applets::snapshot_for_session("applet-express-policy")
            .unwrap()
            .instances
            .is_empty()
    );
}

/// A rejected view must say why. Tool errors are rendered with `{}`, so a
/// cause attached via `.context` never reaches the agent, which then retries
/// blind with variations of the same mistake.
#[tokio::test]
async fn invalid_view_error_names_the_cause() {
    let _guard = crate::storage::lock_test_env();
    let _home = temp_home();
    let _desktop = crate::tool::interactive::attach_desktop("applet-invalid-view");
    let error = AppletTool::new()
        .execute(
            json!({"title":"T","view":{"type":"table",
                "columns":[{"key":"name","label":"Name"}],
                "rows":[{"name":"Ada"}]}}),
            context("applet-invalid-view", "call-1"),
        )
        .await
        .expect_err("object-shaped table columns are rejected");
    let shown = format!("{error}");
    assert!(shown.starts_with("invalid view: "), "{shown}");
    assert!(shown.contains("invalid `table` node"), "{shown}");
    assert!(shown.contains("expected a string"), "{shown}");
}
