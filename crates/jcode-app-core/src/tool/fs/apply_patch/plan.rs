use super::{PatchHunk, generate_diff_summary, publish_file_touch, render_update};
use crate::tool::{ToolContext, ToolOutput, config_edit_notice::ConfigEditWatch, edit_stats};
use crate::tool::{file_commit, file_commit::FileSnapshot, file_diff};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

struct PlannedFile {
    snapshot: FileSnapshot,
    original: Option<Vec<u8>>,
    pending: Pending,
}

enum Pending {
    Unchanged,
    Replace(String),
    Remove,
}

impl PlannedFile {
    fn current_text(&self) -> Result<Option<&str>, std::str::Utf8Error> {
        match &self.pending {
            Pending::Unchanged => self
                .original
                .as_deref()
                .map(std::str::from_utf8)
                .transpose(),
            Pending::Replace(text) => Ok(Some(text)),
            Pending::Remove => Ok(None),
        }
    }

    fn current_exists(&self) -> bool {
        match self.pending {
            Pending::Unchanged => self.snapshot.entry_exists(),
            Pending::Replace(_) => true,
            Pending::Remove => false,
        }
    }
}

fn hunk_paths(hunk: &PatchHunk) -> (&str, Option<&str>) {
    match hunk {
        PatchHunk::AddFile { path, .. } | PatchHunk::DeleteFile { path } => (path, None),
        PatchHunk::UpdateFile { path, move_to, .. } => (path, move_to.as_deref()),
    }
}

pub(super) async fn execute(
    ctx: &ToolContext,
    hunks: Vec<PatchHunk>,
    intent: Option<&str>,
) -> Result<ToolOutput> {
    let risk_ctx = jcode_command_risk::RiskContext::from_env(ctx.working_dir.clone());
    for hunk in &hunks {
        if let PatchHunk::DeleteFile { path } = hunk
            && jcode_command_risk::is_catastrophic_target(
                &ctx.resolve_path(Path::new(path)),
                &risk_ctx,
            )
        {
            return Ok(ToolOutput::new(format!(
                "✗ {path}: refused, this path is protected and must never be deleted by an agent. No changes applied."
            )));
        }
    }

    let config_watch = ConfigEditWatch::begin();
    let paths: BTreeSet<&str> = hunks
        .iter()
        .flat_map(|hunk| {
            let (source, destination) = hunk_paths(hunk);
            std::iter::once(source).chain(destination)
        })
        .collect();
    let locks =
        file_commit::lock_all(paths.iter().map(|path| ctx.resolve_path(Path::new(path)))).await;
    let mut targets = BTreeSet::new();
    let mut files = BTreeMap::new();
    for path in paths {
        let resolved = ctx.resolve_path(Path::new(path));
        let (snapshot, original) = file_commit::observe(resolved).await?;
        anyhow::ensure!(
            targets.insert(snapshot.target().to_owned()),
            "duplicate patch target: {path}"
        );
        files.insert(
            path,
            PlannedFile {
                snapshot,
                original,
                pending: Pending::Unchanged,
            },
        );
    }

    // Replay hunks in memory so repeated hunks and move chains see previous changes.
    let mut results = Vec::new();
    for hunk in &hunks {
        let (path, destination) = hunk_paths(hunk);
        let file = files.get_mut(path).expect("snapshot for every patch path");
        match hunk {
            PatchHunk::AddFile { contents, .. } => {
                results.push(result_line(format!("✓ {path}: created"), "", contents));
                file.pending = Pending::Replace(contents.clone());
            }
            PatchHunk::DeleteFile { .. } => {
                anyhow::ensure!(
                    file.current_exists(),
                    "{path}: file to delete does not exist"
                );
                let old = file.current_text().ok().flatten().unwrap_or("");
                results.push(result_line(format!("✓ {path}: deleted"), old, ""));
                file.pending = Pending::Remove;
            }
            PatchHunk::UpdateFile { chunks, .. } => {
                let old = file
                    .current_text()
                    .with_context(|| format!("{path}: file is not UTF-8"))?
                    .with_context(|| format!("{path}: file to update does not exist"))?;
                let contents = render_update(Path::new(path), old, chunks)?;
                let mut message = format!("✓ {path}: modified ({} hunks)", chunks.len());
                if let Some(dest) = destination {
                    message.push_str(&format!(", moved to {dest}"));
                }
                results.push(result_line(message, old, &contents));
                if let Some(dest) = destination {
                    anyhow::ensure!(dest != path, "{path}: move destination equals source");
                    file.pending = Pending::Remove;
                    files
                        .get_mut(dest)
                        .expect("snapshot for every move destination")
                        .pending = Pending::Replace(contents);
                } else {
                    file.pending = Pending::Replace(contents);
                }
            }
        }
    }

    let mut unified = String::new();
    let mut simple_moves = BTreeMap::new();
    // Pair simple moves for the diff and line counts. Do not hide a destination preimage.
    for hunk in &hunks {
        let (path, destination) = hunk_paths(hunk);
        if let Some(dest) = destination
            && !simple_moves.contains_key(path)
            && !simple_moves.contains_key(dest)
            && let (Some(old), None, None, Ok(Some(new))) = (
                files[path]
                    .original
                    .as_deref()
                    .and_then(|bytes| std::str::from_utf8(bytes).ok()),
                files[dest].original.as_ref(),
                files[path].current_text()?,
                files[dest].current_text(),
            )
        {
            unified.push_str(&file_diff::unified(path, dest, old, new));
            simple_moves.insert(path, Some(dest));
            simple_moves.insert(dest, None);
        }
    }

    let mut writes = Vec::new();
    let mut deletes = Vec::new();
    let mut reports = BTreeMap::new();
    for (path, file) in files {
        let existed = file.snapshot.entry_exists();
        let (new, verb) = match file.pending {
            Pending::Unchanged => continue,
            Pending::Replace(text) => (Some(text), if existed { "modified" } else { "created" }),
            Pending::Remove if existed => (None, "deleted"),
            Pending::Remove => continue,
        };
        let old = file.original.map(String::from_utf8).transpose();
        let new_text = new.as_deref().unwrap_or("");
        if !simple_moves.contains_key(path)
            && let Ok(old) = &old
        {
            let old_path = if existed { path } else { "/dev/null" };
            let new_path = if new.is_some() { path } else { "/dev/null" };
            unified.push_str(&file_diff::unified(
                old_path,
                new_path,
                old.as_deref().unwrap_or(""),
                new_text,
            ));
        }
        reports.insert(path, (verb, old, new.clone()));
        if let Some(new) = new {
            writes.push(file.snapshot.replace(new.into_bytes()));
        } else {
            deletes.push(file.snapshot.remove());
        }
    }

    // A failed move should leave its source rather than delete it before writing the destination.
    writes.extend(deletes);
    file_commit::commit_all(
        locks,
        writes,
        crate::tool::session_policy::checkout_to_protect(ctx),
    )
    .await?;
    for (&path, (verb, old, new)) in &reports {
        let old_text = old
            .as_ref()
            .ok()
            .and_then(|text| text.as_deref())
            .unwrap_or("");
        let new_text = new.as_deref().unwrap_or("");
        match simple_moves.get(path) {
            Some(Some(dest)) => {
                let (_, _, moved) = &reports[*dest];
                edit_stats::record(ctx, old_text, moved.as_deref().unwrap_or(""), false).await;
            }
            Some(None) => (),
            None => edit_stats::record(ctx, old_text, new_text, old.is_err()).await,
        }
        publish_file_touch(
            ctx,
            &ctx.resolve_path(Path::new(path)),
            verb,
            &generate_diff_summary(old_text, new_text),
            edit_stats::line_delta(old_text, new_text),
            intent,
        );
    }
    let mut body = if results.is_empty() {
        "No changes applied".into()
    } else {
        results.join("\n")
    };
    config_watch.finish(&mut body);
    let title = reports
        .first_key_value()
        .filter(|_| reports.len() == 1)
        .map_or_else(
            || format!("{} files", reports.len()),
            |(&path, _)| path.to_owned(),
        );
    Ok(file_diff::attach(ToolOutput::new(body), unified).with_title(title))
}

fn result_line(mut message: String, old: &str, new: &str) -> String {
    let diff = generate_diff_summary(old, new);
    if !diff.is_empty() {
        message.push('\n');
        message.push_str(&diff);
    }
    message
}
