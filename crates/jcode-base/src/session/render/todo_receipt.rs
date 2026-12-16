use crate::message::ContentBlock;
use anyhow::{Context, Result};
use jcode_task_types::TodoItem;
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::{borrow::Cow, collections::HashSet, fs, io::Read};

use super::super::{Session, tool_result_dir};

#[cfg(test)]
#[path = "skill_receipt_tests.rs"]
mod skill_receipt_tests;

const MAX_SNAPSHOT_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Deserialize)]
struct Receipt {
    snapshot: String,
}

#[derive(Deserialize)]
struct Snapshot {
    todos: Vec<serde_json::Map<String, Value>>,
    plan: Box<RawValue>,
    #[serde(default)]
    goals: Option<Box<RawValue>>,
}

/// Expand a model-only todo receipt for clients, using the immutable snapshot
/// from that write, not the current plan. The receipt itself stays in history
/// for provider replay. Missing snapshots leave the original result visible.
pub fn tool_result_for_display<'a>(session: &str, name: &str, content: &'a str) -> Cow<'a, str> {
    if name == "todo" {
        match receipt_snapshot(content).and_then(|parts| {
            parts.map_or(Ok(None), |(digest, updates)| {
                render(session, &digest, updates)
            })
        }) {
            Ok(Some(card)) => return Cow::Owned(card),
            Ok(None) => {}
            Err(error) => {
                crate::logging::warn(&format!("Could not render todo receipt: {error:#}"))
            }
        }
    }
    Cow::Borrowed(content)
}

fn receipt_snapshot(content: &str) -> Result<Option<(String, &str)>> {
    let Some((receipt, tail)) = content
        .strip_prefix("Todo delta:\n")
        .and_then(|s| s.split_once('\n'))
    else {
        return Ok(None);
    };
    let Some(updates) = tail.strip_prefix("Use read_result to open the snapshot.") else {
        return Ok(None);
    };
    let Receipt { snapshot } = serde_json::from_str(receipt)?;
    Ok(snapshot
        .strip_prefix("result:")
        .filter(|digest| digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(|digest| (digest.to_owned(), updates)))
}

pub(in crate::session) fn link_inherited_snapshots(
    parent: &Session,
    child: &Session,
) -> Result<()> {
    let mut todo_calls = HashSet::new();
    let mut linked = HashSet::new();
    for block in parent
        .iter_messages_from(0)
        .flat_map(|msg| msg.content.iter())
    {
        match block {
            ContentBlock::ToolUse { id, name, .. } if name == "todo" => {
                todo_calls.insert(id.as_str());
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } if todo_calls.contains(tool_use_id.as_str()) => {
                let Ok(Some((digest, _))) = receipt_snapshot(content) else {
                    continue;
                };
                if !linked.insert(digest.clone()) {
                    continue;
                }
                let source = tool_result_dir(parent.id())?.join(&digest);
                match fs::symlink_metadata(&source) {
                    Ok(meta) if meta.is_file() => {}
                    Ok(_) => continue,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(err).context("inspect inherited todo snapshot"),
                }
                let target = tool_result_dir(child.id())?;
                fs::create_dir_all(&target)?;
                // Each child owns its link even if the parent is later pruned.
                match fs::hard_link(source, target.join(digest)) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(err) => return Err(err).context("link inherited todo snapshot"),
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn render(session: &str, digest: &str, updates: &str) -> Result<Option<String>> {
    let path = tool_result_dir(session)?.join(digest);
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_SNAPSHOT_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SNAPSHOT_BYTES {
        return Ok(None);
    }
    let Snapshot { todos, plan, goals } = serde_json::from_slice(&bytes)?;
    let todos = serde_json::to_string(&card_rows(todos)?)?;
    let plan = plan.get();
    // The receipt sends the model only the goal groups it touched. The card
    // still needs every assessment, and the snapshot kept them.
    let goals = goals
        .as_deref()
        .map(RawValue::get)
        .filter(|goals| *goals != "[]" && *goals != "null");
    let updates = if goals.is_some() {
        strip_goals_section(updates)
    } else {
        Cow::Borrowed(updates)
    };
    let mut card = todos;
    if plan != "{}" {
        card.push_str("\n\nPlan:\n");
        card.push_str(plan);
    }
    if let Some(goals) = goals {
        card.push_str("\n\nGoals:\n");
        card.push_str(goals);
    }
    card.push_str(&updates);
    Ok(Some(card))
}

/// Drop the receipt's reduced `Goals:` section so the snapshot's full one is
/// the only one the card parser reads.
fn strip_goals_section(updates: &str) -> Cow<'_, str> {
    let Some(start) = updates.find("\n\nGoals:\n") else {
        return Cow::Borrowed(updates);
    };
    let body_start = start + "\n\nGoals:\n".len();
    let body = &updates[body_start..];
    let mut stream = serde_json::Deserializer::from_str(body).into_iter::<Vec<Value>>();
    if !matches!(stream.next(), Some(Ok(_))) {
        return Cow::Borrowed(updates);
    }
    let end = body_start + stream.byte_offset();
    Cow::Owned(format!("{}{}", &updates[..start], &updates[end..]))
}

fn card_rows(rows: Vec<serde_json::Map<String, Value>>) -> serde_json::Result<Vec<TodoItem>> {
    rows.into_iter()
        .map(|mut row| {
            if let Some(name) = row.remove("name") {
                row.insert("id".into(), name.clone());
                row.insert("content".into(), name);
            }
            for (public, card) in [
                ("description", "details"),
                ("lane_dependencies", "lane_after"),
            ] {
                if let Some(value) = row.remove(public) {
                    row.insert(card.into(), value);
                }
            }
            serde_json::from_value(Value::Object(row))
        })
        .collect()
}
