use super::{ToolContext, apply_patch, file_commit};
use crate::hooks::{GateDecision, GateOutcome};
use anyhow::Result;
use serde_json::Value;
use std::path::Path;

pub(super) async fn gate(
    tool: &str,
    input: &Value,
    ctx: &ToolContext,
    native_budget: bool,
) -> Result<Option<GateOutcome>> {
    if !native_budget && !crate::hooks::hook_configured("pre_tool", Some(tool)) {
        return Ok(None);
    }
    let cwd = ctx
        .working_dir
        .as_ref()
        .map(|dir| dir.display().to_string());
    let mut outcome =
        crate::hooks::run_pre_tool_gate(&ctx.session_id, cwd.as_deref(), tool, &input.to_string())
            .await;
    if native_budget && !matches!(outcome.decision, GateDecision::Block { .. }) {
        block_protected_write(tool, input, ctx, &mut outcome)?;
    }
    Ok(Some(outcome))
}

/// Refuse a worker call whose write destination is the daemon's budget
/// ledger, a hook, or the Jcode config. Only the destination counts: a report
/// or source file that merely names these paths is allowed.
fn block_protected_write(
    tool: &str,
    input: &Value,
    ctx: &ToolContext,
    outcome: &mut GateOutcome,
) -> Result<()> {
    let input = outcome.updated_input.as_ref().unwrap_or(input);
    let targets = match tool {
        "edit" | "write" => input["file_path"]
            .as_str()
            .map(str::to_owned)
            .into_iter()
            .collect(),
        "apply_patch" => {
            let Some(text) = input["patch_text"].as_str() else {
                return Ok(());
            };
            apply_patch::target_paths(text)?
        }
        "bash" => {
            let Some(command) = input["command"].as_str() else {
                return Ok(());
            };
            let risk = jcode_command_risk::RiskContext::from_env(ctx.working_dir.clone());
            jcode_command_risk::write_targets(command, &risk)
                .into_iter()
                .map(|path| path.display().to_string())
                .collect()
        }
        _ => return Ok(()),
    };
    if targets.is_empty() {
        return Ok(());
    }

    let home = file_commit::target_path(&crate::storage::jcode_dir()?)?;
    let hooks = home.join("hooks");
    let resolved_hooks = file_commit::target_path(&hooks);
    let ledger = home.join(jcode_base::worker_budget::LEDGER_FILENAME);
    let protected_files = [
        home.join("config.toml"),
        home.join("push-freeze"),
        ledger.with_extension("sqlite3-wal"),
        ledger.with_extension("sqlite3-shm"),
        ledger.with_extension("sqlite3-journal"),
        ledger,
        home.join(concat!("worker-budget", ".json")),
        home.join(concat!("worker-budget", "-state.json")),
    ]
    .map(|entry| (file_commit::target_path(&entry), entry));
    let is_protected = |path: &Path| {
        path.starts_with(&hooks)
            || resolved_hooks
                .as_ref()
                .is_ok_and(|dir| path.starts_with(dir))
            || protected_files.iter().any(|(resolved, entry)| {
                entry == path || resolved.as_deref().is_ok_and(|resolved| resolved == path)
            })
    };

    // A wildcard names every file it matches, so a pattern whose literal
    // prefix reaches a protected entry counts.
    let glob_hits_protected = |path: &Path| {
        let text = path.to_string_lossy();
        let Some(at) = text.find(['*', '?', '[']) else {
            return false;
        };
        let prefix = &text[..at];
        protected_files
            .iter()
            .any(|(_, entry)| entry.to_string_lossy().starts_with(prefix))
            || hooks.to_string_lossy().starts_with(prefix)
            || path.starts_with(&hooks)
    };
    if targets.iter().any(|path| {
        let path = ctx.resolve_path(Path::new(path));
        if glob_hits_protected(&path) {
            return true;
        }
        let protected_entry = path
            .parent()
            .zip(path.file_name())
            .is_some_and(|(parent, name)| {
                let parent = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
                file_commit::target_path(parent)
                    .is_ok_and(|parent| is_protected(&parent.join(name)))
            });
        protected_entry
            || file_commit::target_path(&path)
                .as_deref()
                .is_ok_and(&is_protected)
    }) {
        outcome.decision = GateDecision::Block {
            reason: "Workers may not change their budget, hooks or Jcode config".into(),
        };
        outcome.updated_input = None;
    }
    Ok(())
}

#[cfg(test)]
#[path = "worker_write_guard_tests.rs"]
mod tests;
