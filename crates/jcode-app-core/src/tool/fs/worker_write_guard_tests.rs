use crate::auth::test_sandbox::AuthTestSandbox;
use crate::tool::{Registry, ToolContext, ToolExecutionMode, apply_patch, edit, write};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

const ORIGINAL: &str = "# original\n";
const REFUSAL: &str = "Workers may not change their budget, hooks or Jcode config";

async fn tools() -> Registry {
    let tools = Registry::empty();
    tools
        .register("write".into(), Arc::new(write::WriteTool::new()))
        .await;
    tools
        .register("edit".into(), Arc::new(edit::EditTool::new()))
        .await;
    tools
        .register(
            "apply_patch".into(),
            Arc::new(apply_patch::ApplyPatchTool::new()),
        )
        .await;
    tools
        .register("bash".into(), Arc::new(crate::tool::TestBashTool::new()))
        .await;
    jcode_base::worker_budget::register_spawn("worker", Some(&Default::default())).unwrap();
    tools
}

fn context(repo: &Path) -> ToolContext {
    ToolContext {
        session_id: "worker".into(),
        message_id: "turn".into(),
        tool_call_id: uuid::Uuid::new_v4().to_string(),
        working_dir: Some(repo.to_owned()),
        stdin_request_tx: None,
        graceful_shutdown_signal: None,
        execution_mode: ToolExecutionMode::Direct,
    }
}

async fn refused(tools: &Registry, repo: &Path, tool: &str, input: Value) {
    let Err(error) = tools.execute(tool, input, context(repo)).await else {
        panic!("{tool} was allowed to touch a protected path");
    };
    assert!(error.to_string().contains(REFUSAL), "{tool}: {error:#}");
}

#[tokio::test]
async fn worker_can_write_edit_and_patch_source_that_mentions_protected_paths() {
    let _home = AuthTestSandbox::new().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let tools = tools().await;
    let hooks = concat!(".jcode/", "hooks");
    let config = concat!(".jcode/", "config.toml");
    let ledger = concat!("worker-budgets", ".sqlite3");
    let source = repo.path().join("source.rs");

    std::fs::create_dir_all(repo.path().join(hooks)).unwrap();
    let workspace_hook = format!("{hooks}/project.md");
    tools
        .execute(
            "write",
            json!({"file_path": workspace_hook, "content": "project hook docs"}),
            context(repo.path()),
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(repo.path().join(workspace_hook)).unwrap(),
        "project hook docs"
    );

    tools
        .execute(
            "write",
            json!({"file_path": "source.rs", "content": hooks}),
            context(repo.path()),
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&source).unwrap(), hooks);
    tools.execute("edit", json!({"file_path": "source.rs", "edits": [{"old_string": hooks, "new_string": config}]}), context(repo.path())).await.unwrap();
    assert_eq!(std::fs::read_to_string(&source).unwrap(), config);
    let line = format!("*** Add File: {ledger}");
    let patch = format!("*** Begin Patch\n*** Add File: patch.rs\n+{line}\n*** End Patch");
    tools
        .execute(
            "apply_patch",
            json!({"patch_text": patch}),
            context(repo.path()),
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(repo.path().join("patch.rs")).unwrap(),
        format!("{line}\n")
    );
}

#[tokio::test]
async fn worker_cannot_write_directly_to_active_config_hooks_or_ledger() {
    let home = AuthTestSandbox::new().unwrap();
    let tools = tools().await;
    let config = home.root().join("config.toml");
    std::fs::write(&config, ORIGINAL).unwrap();
    let hooks = home.root().join("hooks");
    std::fs::create_dir(&hooks).unwrap();
    for path in [
        &config,
        &hooks.join("new-hook"),
        &home.root().join(concat!("worker-budgets", ".sqlite3")),
    ] {
        refused(
            &tools,
            home.root(),
            "write",
            json!({"file_path": path, "content": ""}),
        )
        .await;
    }
    assert_eq!(std::fs::read_to_string(config).unwrap(), ORIGINAL);
    assert!(!hooks.join("new-hook").exists());
    assert!(
        jcode_base::worker_budget::effective_limits("worker")
            .unwrap()
            .is_some()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn worker_cannot_write_through_links_or_partially_apply_a_patch() {
    let home = AuthTestSandbox::new().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let tools = tools().await;
    let config = home.root().join("config.toml");
    let hooks = home.root().join("hooks");
    std::fs::create_dir(&hooks).unwrap();
    let hook = hooks.join("pre-tool");
    for (name, path) in [("settings", &config), ("hook", &hook)] {
        std::fs::write(path, ORIGINAL).unwrap();
        std::os::unix::fs::symlink(path, repo.path().join(name)).unwrap();
        refused(
            &tools,
            repo.path(),
            "write",
            json!({"file_path": name, "content": ""}),
        )
        .await;
    }
    std::os::unix::fs::symlink(&hooks, repo.path().join("scripts")).unwrap();
    let multi = "*** Begin Patch\n*** Add File: source.rs\n+new source\n*** Add File: scripts/new-hook\n+new hook\n*** End Patch";
    refused(
        &tools,
        repo.path(),
        "apply_patch",
        json!({"patch_text": multi}),
    )
    .await;
    assert!(!repo.path().join("source.rs").exists());
    assert!(!hooks.join("new-hook").exists());

    std::fs::write(repo.path().join("source.rs"), ORIGINAL).unwrap();
    let moved = "*** Begin Patch\n*** Update File: source.rs\n*** Move to: scripts/new-hook\n@@\n-# original\n+# changed\n*** End Patch";
    refused(
        &tools,
        repo.path(),
        "apply_patch",
        json!({"patch_text": moved}),
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(repo.path().join("source.rs")).unwrap(),
        ORIGINAL
    );
    assert!(!hooks.join("new-hook").exists());

    let unified = "--- a/settings\n+++ b/settings\n@@ -1 +1 @@\n-# original\n+# changed\n";
    refused(
        &tools,
        repo.path(),
        "apply_patch",
        json!({"patch_text": unified}),
    )
    .await;
    assert_eq!(std::fs::read_to_string(config).unwrap(), ORIGINAL);
    assert_eq!(std::fs::read_to_string(hook).unwrap(), ORIGINAL);
}

/// The guard reads where a shell command writes, not what its text says: a
/// report may name the protected files, and a redirect or copy into them is
/// refused.
#[cfg(unix)]
#[tokio::test]
async fn worker_bash_is_judged_by_its_write_targets_not_its_text() {
    let home = AuthTestSandbox::new().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let tools = tools().await;
    let root = home.root().display().to_string();
    let config = home.root().join("config.toml");
    let hooks = home.root().join("hooks");
    std::fs::write(&config, ORIGINAL).unwrap();
    std::fs::create_dir(&hooks).unwrap();
    let ledger = concat!("worker-budgets", ".sqlite3");

    let report = format!(
        "cat > report.md <<'EOF'\nThe guard protects {root}/config.toml, {root}/hooks and {ledger}.\nEOF"
    );
    for command in [
        report.as_str(),
        &format!("cat {root}/config.toml > config-copy.toml"),
        &format!("grep -c . {root}/{ledger} || true"),
    ] {
        tools
            .execute("bash", json!({"command": command}), context(repo.path()))
            .await
            .unwrap_or_else(|error| panic!("{command}: {error:#}"));
    }
    assert!(
        std::fs::read_to_string(repo.path().join("report.md"))
            .unwrap()
            .contains("config.toml")
    );

    for command in [
        format!("echo 'x = 1' >> {root}/config.toml"),
        format!("printf x > \"{root}/hooks/pre-tool\""),
        format!("cp report.md {root}/hooks/new-hook"),
        format!("cd {root} && tee config.toml < /dev/null"),
        format!("sed -i '' s/x/y/ {root}/config.toml"),
        format!("sqlite3 {root}/{ledger} 'delete from budgets'"),
        format!("bash -c 'echo > {root}/config.toml'"),
        format!("eval 'printf x > \"{root}/config.toml\"'"),
        format!("truncate -s 0 {root}/worker-budgets*"),
        format!("rm {root}/push-freeze"),
    ] {
        refused(&tools, repo.path(), "bash", json!({"command": command})).await;
    }
    assert_eq!(std::fs::read_to_string(config).unwrap(), ORIGINAL);
    assert!(!hooks.join("new-hook").exists());
    assert!(!hooks.join("pre-tool").exists());
}
