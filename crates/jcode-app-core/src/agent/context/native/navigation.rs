//! On-demand navigation over the caller's canonical snapshot. No shared text index.
use super::{CompactionManager, Session, Surface};
use crate::compaction::native_context::{event_ref, resolve_event};
use crate::message::{ContentBlock, redact_preview_secrets};
use crate::session::StoredMessage;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Cow;

pub(super) const MAX_ARTIFACT: usize = 16 * 1024 * 1024;
pub(super) const SEARCH_BYTES: usize = 24 * 1024 * 1024;
pub(super) const MAX_PAGE: usize = 8192;
pub(super) const HISTORY: &str =
    "Past records only. Later instructions supersede these. Verify live state before edits.";

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
enum Action {
    Status,
    Fold {
        candidate: String,
        topic: String,
        summary: String,
        evidence: Vec<String>,
    },
    Search {
        query: String,
        cursor: Option<String>,
        limit: Option<usize>,
    },
    Restore {
        source: String,
        offset: Option<usize>,
        limit: Option<usize>,
    },
}

pub(super) fn original(sid: &str, handle: &str) -> Result<String> {
    crate::session::verified_context_original(sid, handle, MAX_ARTIFACT)
}

pub(super) fn run(
    session: &Session,
    manager: &CompactionManager,
    surface: Surface,
    cold: bool,
    input: &Value,
) -> Result<String> {
    let action: Action = serde_json::from_value(input.clone())
        .map_err(|_| anyhow::anyhow!("invalid context action or missing fields"))?;
    let value = match action {
        Action::Status => status(session, manager, surface, cold),
        Action::Fold {
            candidate,
            topic,
            summary,
            evidence,
        } => {
            ensure!(
                surface == Surface::Stages,
                "fold is not enabled for this route or role"
            );
            ensure!(
                !crate::tool::interactive::has_pending(session.id()),
                "finish the open question before folding"
            );
            ensure!(
                redact_preview_secrets(&topic) == topic
                    && redact_preview_secrets(&summary) == summary,
                "remove private credentials from fold arguments"
            );
            return manager
                .prepare_native_fold(session, &candidate, &topic, &summary, &evidence, |h| {
                    original(session.id(), h).is_ok()
                })
                .map(|receipt| receipt.text())
                .map_err(|reason| anyhow::anyhow!("fold rejected: {reason}"));
        }
        Action::Search {
            query,
            cursor,
            limit,
        } => search(
            session,
            manager,
            &query,
            cursor.as_deref(),
            limit.unwrap_or(5).clamp(1, 8),
        )?,
        Action::Restore {
            source,
            offset,
            limit,
        } => restore(
            session,
            manager,
            &source,
            offset.unwrap_or(0),
            limit.unwrap_or(2048).clamp(1, 4096),
        )?,
    };
    let output = serde_json::to_string(&value)?;
    ensure!(output.len() <= MAX_PAGE, "page too large, reduce limit");
    Ok(output)
}

fn status(session: &Session, manager: &CompactionManager, surface: Surface, cold: bool) -> Value {
    let blocks = manager.native_context_blocks(session);
    let listed: Vec<_> = blocks.iter().rev().take(6).map(|block| json!({
        "id":block.id, "topic":block.topic, "applied":surface == Surface::Stages
            && manager.native_context_block_in_last_request(session, block),
        "applied_previously":block.applied(), "before":block.before_tokens, "after":block.after_tokens,
    })).collect();
    let question = crate::tool::interactive::has_pending(session.id());
    let offers = if surface == Surface::Stages && !question {
        manager
            .native_context_offers(session)
            .into_iter()
            .filter_map(|mut offer| {
                // Each pair stores call, result. Only publish references that a
                // restore can read. The ledger retains the complete pair identity.
                offer.sources = offer.sources.into_iter().skip(1).step_by(2).collect();
                offer
                    .sources
                    .iter()
                    .all(|id| event_source(session, id).is_ok())
                    .then_some(offer)
            })
            .collect()
    } else {
        Vec::new()
    };
    let protected = if surface == Surface::Sources {
        "source navigation only on this route, role or setting"
    } else if question {
        "open question"
    } else if manager.is_compacting() {
        "ordinary compaction in progress"
    } else if offers.is_empty() {
        "no profitable closed group outside the latest work, decisions and dependent provider content"
    } else {
        "only listed candidates are eligible. Keep decisions, corrections and pending work"
    };
    let mut omitted = 0usize;
    let mut hidden_messages = 0usize;
    for block in &blocks {
        if surface == Surface::Stages
            && manager.native_context_block_in_last_request(session, block)
        {
            omitted = omitted.saturating_add(block.before_tokens);
            hidden_messages += block.sources.len();
        }
    }
    let (history, occupied) = manager.native_context_usage(session, omitted);
    json!({
        "budget":manager.token_budget(), "occupied_estimate":occupied,
        "remaining_estimate": manager.token_budget().saturating_sub(occupied),
        "history_estimate":history, "source_tokens_hidden":omitted,
        "summary_estimate":manager.summary_tokens(),
        "system_tools_estimate":manager.token_estimate().saturating_sub(manager.summary_tokens()),
        "active_messages":session.message_count().saturating_sub(manager.compacted_count()).saturating_sub(hidden_messages),
        "checkpoint":manager.compacted_count(),
        "candidates":offers, "protected":protected, "blocks":listed, "block_count":blocks.len(),
        "cache":if cold {"cold or rebuilding"} else {"defer until cold or rebuilding"},
        "cost":"Estimated tokens only, prices unknown. A warm rewrite risks suffix_tokens. For 3 future calls compare 3 x (before - after) to one summary generation. After includes the receipt and a 96-token restore allowance per call."
    })
}

pub(super) fn visible(session: &Session, row: &StoredMessage) -> bool {
    row.display_role.is_none()
        && row.memory.is_none()
        && row.ask.is_none()
        && row.author.is_none()
        && row.attachment_data.is_none()
        && (session.parent_id().is_none() && !session.is_swarm_worker()
            || row.timestamp.is_some_and(|t| t > session.created_at()))
}

pub(super) fn result_handle(text: &str) -> Option<&str> {
    if let Some(suffix) = text.strip_suffix(']') {
        if let Some((_, handle)) = suffix.rsplit_once("\n[Original: use read_result ") {
            return Some(handle);
        }
        if let Some(elided) = suffix.strip_prefix("[elided tool_result ") {
            return elided.rsplit_once("; use read_result ").map(|(_, h)| h);
        }
    }
    let line = text.lines().next()?;
    let receipt = line
        .strip_prefix("Result stored (")
        .or_else(|| line.strip_prefix("Context digest ("))?;
    let (size, suffix) = receipt.split_once(" bytes)")?;
    if size.parse::<usize>().is_err() {
        return None;
    }
    if let Some(handle) = suffix.strip_prefix(": ") {
        return handle.split('.').next();
    }
    let descriptor = text.split_once(". Use read_result.\n")?.1;
    #[derive(Deserialize)]
    struct Receipt<'a> {
        handle: &'a str,
    }
    let Ok(receipt) = serde_json::from_str::<Receipt<'_>>(descriptor) else {
        return None;
    };
    Some(receipt.handle)
}

struct Source<'a> {
    text: Cow<'a, str>,
    kind: &'static str,
    error: bool,
}

// Restored passages are copies, not new sources. Only follow a result
// with its own visible tool call in the same group. Never expose internal
// tool inputs, hidden reasoning or a sibling session's inherited sources.
pub(super) fn original_result(session: &Session, index: usize, id: &str) -> bool {
    for previous in session.iter_messages().take(index).rev().take(64) {
        if !visible(session, previous) {
            return false;
        }
        if previous.role == crate::message::Role::Assistant {
            return previous.content.iter().any(|block| matches!(block,
                ContentBlock::ToolUse { id: call, name, .. }
                if call == id && !matches!(name.trim_start_matches("functions."), "context" | "read_result")
            ));
        }
        if previous
            .content
            .iter()
            .any(|block| !matches!(block, ContentBlock::ToolResult { .. }))
        {
            break;
        }
    }
    false
}

fn material<'a>(
    session: &Session,
    index: usize,
    block: &'a ContentBlock,
) -> Result<Option<Source<'a>>> {
    match block {
        ContentBlock::Text { text, .. } if !text.trim_start().starts_with("<system-reminder>") => {
            Ok(Some(Source {
                text: Cow::Borrowed(text),
                kind: "message",
                error: false,
            }))
        }
        ContentBlock::ToolResult {
            content,
            is_error,
            tool_use_id,
            ..
        } if original_result(session, index, tool_use_id) => {
            let (text, kind) = if let Some(handle) = result_handle(content) {
                (
                    Cow::Owned(
                        original(session.id(), handle)
                            .map_err(|_| anyhow::anyhow!("historical artifact unavailable"))?,
                    ),
                    "artifact",
                )
            } else {
                (Cow::Borrowed(content.as_str()), "tool_result")
            };
            Ok(Some(Source {
                text,
                kind,
                error: is_error.unwrap_or(false),
            }))
        }
        _ => Ok(None),
    }
}

pub(super) fn semantic_source_visible(
    session: &Session,
    index: usize,
    block: &ContentBlock,
) -> bool {
    match block {
        ContentBlock::Text { text, .. } => {
            let text = text.trim_start();
            !text.is_empty() && !text.starts_with("<system-reminder>")
        }
        ContentBlock::ToolResult { tool_use_id, .. } => {
            original_result(session, index, tool_use_id)
        }
        _ => false,
    }
}

// Bind only the visible block. Whole-row event IDs also cover provider-owned
// blocks and tool arguments, which the semantic scan does not need to read.
pub(super) fn passage_id(
    session: &Session,
    index: usize,
    part: usize,
    block: &ContentBlock,
) -> Option<String> {
    let row = session.message_at(index)?;
    let block_identity = match block {
        ContentBlock::Text { text, .. } if text.len() <= MAX_ARTIFACT => {
            ("text", Sha256::digest(text.as_bytes()), "", false)
        }
        ContentBlock::ToolResult {
            content,
            tool_use_id,
            is_error,
            ..
        } if content.len() <= MAX_ARTIFACT => (
            "result",
            Sha256::digest(content.as_bytes()),
            tool_use_id.as_str(),
            is_error.unwrap_or(false),
        ),
        _ => return None,
    };
    let (kind, digest, call, error) = block_identity;
    let Ok(identity) = serde_json::to_vec(&(
        session.id(),
        session.migration_epoch(),
        &row.id,
        &row.role,
        row.timestamp,
        index,
        part,
        (kind, &digest[..], call, error),
    )) else {
        crate::logging::warn("Unable to encode context passage identity");
        return None;
    };
    let digest = Sha256::digest(identity);
    Some(format!("passage:{index}:{part}:{digest:x}"))
}

pub(super) fn passage_parts(source: &str) -> Option<(usize, usize)> {
    let mut fields = source.split(':');
    (fields.next()? == "passage").then_some(())?;
    let (Ok(index), Ok(part)) = (
        fields.next()?.parse::<usize>(),
        fields.next()?.parse::<usize>(),
    ) else {
        return None;
    };
    let digest = fields.next()?;
    (digest.len() == 64 && fields.next().is_none()).then_some((index, part))
}

fn passage_source(session: &Session, source: &str) -> Result<Source<'static>> {
    let (index, part) = passage_parts(source).context("invalid passage")?;
    let row = session
        .message_at(index)
        .filter(|row| visible(session, row))
        .context("stale or inaccessible passage")?;
    let block = row
        .content
        .get(part)
        .context("stale or inaccessible passage")?;
    ensure!(
        semantic_source_visible(session, index, block)
            && passage_id(session, index, part, block).as_deref() == Some(source),
        "stale or inaccessible passage"
    );
    let item = material(session, index, block)?.context("stale or inaccessible passage")?;
    Ok(Source {
        text: Cow::Owned(item.text.into_owned()),
        kind: item.kind,
        error: item.error,
    })
}

fn event_source(session: &Session, source: &str) -> Result<Source<'static>> {
    let (reference, part) = match source.split_once('#') {
        Some((r, index)) => (
            r,
            Some(index.parse::<usize>().context("invalid source part")?),
        ),
        None => (source, None),
    };
    let index = resolve_event(session, reference).context("stale or inaccessible source")?;
    let row = session
        .message_at(index)
        .filter(|row| visible(session, row))
        .context("stale or inaccessible source")?;
    for (idx, block) in row.content.iter().enumerate() {
        if part.is_none_or(|n| n == idx)
            && let Some(source) = material(session, index, block)?
        {
            return Ok(Source {
                text: Cow::Owned(source.text.into_owned()),
                kind: source.kind,
                error: source.error,
            });
        }
    }
    bail!("source has no visible text")
}

fn restore(
    session: &Session,
    manager: &CompactionManager,
    id: &str,
    offset: usize,
    limit: usize,
) -> Result<Value> {
    if let Some(id) = id
        .strip_suffix("#summary")
        .filter(|id| id.starts_with("fold:"))
    {
        let block = manager
            .native_context_blocks(session)
            .into_iter()
            .find(|block| block.id == id)
            .context("stale or inaccessible summary")?;
        let summary = block
            .summary(session)
            .context("stale or inaccessible summary")?;
        return restore_page(
            Source {
                text: Cow::Borrowed(summary),
                kind: "fold_summary",
                error: false,
            },
            &format!("{id}#summary"),
            vec![],
            offset,
            limit,
        );
    }
    if id.starts_with("passage:") {
        return restore_page(passage_source(session, id)?, id, vec![], offset, limit);
    }
    let mut sources = Vec::new();
    let mut unavailable = Vec::new();
    let mut selected = id;
    let block_id = id.strip_suffix("#overview");
    let source = if let Some(block) = manager
        .native_context_blocks(session)
        .into_iter()
        .find(|b| b.id == block_id.unwrap_or(id))
    {
        if block_id.is_some() {
            Source {
                text: Cow::Owned(format!(
                    "{}\n{}",
                    block.topic,
                    block
                        .summary(session)
                        .context("inaccessible fold summary")?
                )),
                kind: "fold",
                error: false,
            }
        } else {
            let mut first = None;
            for event in &block.sources {
                let index = resolve_event(session, event).context("stale block")?;
                if let Some(row) = session.message_at(index).filter(|r| visible(session, r))
                    && row.content.iter().any(|b| {
                        matches!(b, ContentBlock::ToolResult {tool_use_id, ..}
                        if original_result(session,index,tool_use_id))
                    })
                {
                    match event_source(session, event) {
                        Ok(source) => {
                            sources.push(event.as_str());
                            if first.is_none() {
                                selected = event;
                                first = Some(source);
                            }
                        }
                        Err(_) => unavailable.push(event.as_str()),
                    }
                }
            }
            first.context("block has no accessible sources")?
        }
    } else {
        ensure!(block_id.is_none(), "stale block");
        event_source(session, selected)?
    };
    let mut page = restore_page(source, selected, sources, offset, limit)?;
    if !unavailable.is_empty() {
        page["incomplete"] = json!(true);
        page["unavailable_sources"] = json!(unavailable);
    }
    Ok(page)
}

fn restore_page(
    source: Source<'_>,
    selected: &str,
    sources: Vec<&str>,
    offset: usize,
    limit: usize,
) -> Result<Value> {
    let text = redact_preview_secrets(&source.text);
    ensure!(
        offset <= text.len() && text.is_char_boundary(offset),
        "offset must be a UTF-8 boundary"
    );
    let mut end = text.floor_char_boundary(offset.saturating_add(limit).min(text.len()));
    // Bound escaped JSON as well as raw UTF-8. Even control characters
    // must yield a usable cursor rather than an unreturnable large page.
    while serde_json::to_string(&text[offset..end])?.len() > MAX_PAGE - 2048 {
        end = text.floor_char_boundary(offset + (end - offset) / 2);
    }
    ensure!(
        end > offset || offset == text.len(),
        "limit smaller than a UTF-8 character"
    );
    let next = (end < text.len()).then_some(end);
    Ok(json!({
        "historical": HISTORY, "source":selected, "sources":sources, "kind":source.kind,
        "is_error":source.error, "offset":offset, "text":&text[offset..end], "next":next,
        "incomplete":next.is_some() || sources.len() > 1, "bytes":text.len(), "redacted":text != source.text,
    }))
}

fn excerpt(
    text: &str,
    query: &str,
    id: impl FnOnce() -> Option<String>,
    kind: &str,
) -> Option<Value> {
    if !text.contains(query) {
        return None;
    }
    let safe = redact_preview_secrets(text);
    let at = safe.find(query)?;
    let start = safe.ceil_char_boundary(at.saturating_sub(64));
    let tail = safe.floor_char_boundary((at + query.len() + 96).min(safe.len()));
    // JSON escapes can make the match itself larger than the preview budget.
    // Drop only its neighbours. A hit must show the complete literal.
    let Ok(encoded) = serde_json::to_string(&safe[start..tail]) else {
        return None;
    };
    let (offset, end) = if encoded.len() > 768 {
        (at, at + query.len())
    } else {
        (start, tail)
    };
    Some(json!({"source":id()?, "kind":kind, "offset":offset, "excerpt":&safe[offset..end]}))
}

fn search(
    session: &Session,
    manager: &CompactionManager,
    query: &str,
    cursor: Option<&str>,
    limit: usize,
) -> Result<Value> {
    ensure!(
        !query.trim().is_empty() && query.len() <= 256,
        "query must be 1..256 UTF-8 bytes"
    );
    // At most 256 input bytes times six for JSON control escapes. Reserve
    // space for references and pagination even for a page of such matches.
    let limit = if serde_json::to_string(query)?.len() > 768 {
        limit.min(4)
    } else {
        limit
    };
    let mut matches = Vec::new();
    let mut skipped = 0usize;
    let mut bytes = 0usize;
    let mut next = None;
    let block_cursor = cursor.and_then(|c| c.strip_prefix("fold/"));
    let (start, part) = if let Some(cursor) = cursor.filter(|_| block_cursor.is_none()) {
        let (id, part) = cursor.rsplit_once('#').context("invalid cursor")?;
        let index = resolve_event(session, id).context("stale cursor")?;
        let part = part.parse::<usize>().context("invalid cursor")?;
        ensure!(
            session
                .message_at(index)
                .is_some_and(|m| visible(session, m) && part < m.content.len()),
            "inaccessible cursor"
        );
        (index + 1, part)
    } else {
        let mut resume = block_cursor;
        for block in manager.native_context_blocks(session).into_iter().rev() {
            if let Some(id) = resume {
                if id != block.id {
                    continue;
                }
                resume = None;
            }
            if matches.len() == limit {
                return Ok(json!({"historical":HISTORY, "matches":matches,
                    "next":format!("fold/{}", block.id), "unavailable":0, "incomplete": true}));
            }
            let text = format!("{}\n{}", block.topic, block.summary(session).unwrap_or(""));
            if let Some(item) = excerpt(
                &text,
                query,
                || Some(format!("{}#overview", block.id)),
                "fold",
            ) {
                matches.push(item);
            }
        }
        ensure!(resume.is_none(), "stale block cursor");
        (session.message_count(), 0)
    };
    'rows: for (idx, row) in session.iter_messages().take(start).enumerate().rev() {
        if !visible(session, row) {
            continue;
        }
        let first = if idx + 1 == start { part } else { 0 };
        for (i, block) in row.content.iter().enumerate().skip(first) {
            if !matches!(
                block,
                ContentBlock::Text { .. } | ContentBlock::ToolResult { .. }
            ) {
                continue;
            }
            if matches.len() == limit || start.saturating_sub(idx) > 512 || bytes >= SEARCH_BYTES {
                next = event_ref(session, idx).map(|r| format!("{r}#{i}"));
                break 'rows;
            }
            let item = match material(session, idx, block) {
                Ok(Some(item)) => item,
                Ok(None) => continue,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            bytes = bytes.saturating_add(item.text.len());
            if let Some(hit) = excerpt(
                &item.text,
                query,
                || event_ref(session, idx).map(|r| format!("{r}#{i}")),
                item.kind,
            ) {
                matches.push(hit);
            }
        }
    }
    Ok(
        json!({"historical":HISTORY, "matches":matches, "next":next, "unavailable":skipped,
       "incomplete": next.is_some() || skipped > 0}),
    )
}
