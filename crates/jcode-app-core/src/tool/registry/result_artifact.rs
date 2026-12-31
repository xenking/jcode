use super::{Tool, ToolContext, ToolEffect, ToolOutput};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

pub(super) const INLINE_BYTES: usize = 16 * 1024;
pub(super) const NATIVE_CONTEXT_MAX_BYTES: usize = 2 * 1024 * 1024;
const PAGE_BYTES: usize = 8 * 1024;
const MAX_ROWS: usize = 256;
const PREVIEW_BYTES: usize = 384;
const TAIL_WINDOW: usize = PREVIEW_BYTES / 2 + 1;
pub(super) const SAMPLE_HANDLE: &str =
    "result:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn path(session: &str, digest: &str) -> Result<PathBuf> {
    ensure!(
        digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid result handle"
    );
    Ok(crate::session::tool_result_dir(session)?.join(digest))
}

fn prefix(text: &str, bytes: usize) -> &str {
    &text[..text.floor_char_boundary(bytes.min(text.len()))]
}

fn keys(value: &Value) -> Option<Vec<&str>> {
    Some(
        value
            .as_object()?
            .keys()
            .take(6)
            .map(|key| prefix(key, 40))
            .collect(),
    )
}

fn publish(path: &Path, text: &str) -> Result<()> {
    let dir = path.parent().context("missing result directory")?;
    private_dir(dir)?;
    let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
    temporary.write_all(text.as_bytes())?;
    publish_file(temporary, path)
}

fn private_dir(dir: &Path) -> Result<()> {
    let parent = dir.parent().context("missing result directory parent")?;
    std::fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if let Some(grandparent) = parent.parent() {
            std::fs::File::open(grandparent)?.sync_all()?;
        }
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(dir) {
            Ok(()) => std::fs::File::open(parent)?.sync_all()?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        ensure!(
            std::fs::symlink_metadata(dir)?.file_type().is_dir(),
            "result directory is not a directory"
        );
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)?;
        ensure!(
            std::fs::symlink_metadata(dir)?.file_type().is_dir(),
            "result directory is not a directory"
        );
    }
    Ok(())
}

fn publish_file(mut temporary: tempfile::NamedTempFile, path: &Path) -> Result<()> {
    temporary.as_file().sync_all()?;
    match temporary.persist_noclobber(path) {
        Ok(_) => {}
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure!(
                std::fs::symlink_metadata(path)?.file_type().is_file(),
                "existing result is not a regular file"
            );
            let mut existing = std::fs::File::open(path)?;
            temporary = error.file;
            temporary.seek(SeekFrom::Start(0))?;
            let mut left = [0; 8192];
            let mut right = [0; 8192];
            loop {
                let count = temporary.read(&mut left)?;
                existing.read_exact(&mut right[..count])?;
                ensure!(
                    left[..count] == right[..count],
                    "existing result differs from content"
                );
                if count == 0 {
                    ensure!(
                        existing.read(&mut right[..1])? == 0,
                        "existing result differs from content"
                    );
                    break;
                }
            }
            existing.sync_all()?;
        }
        Err(error) => return Err(error.error.into()),
    }
    #[cfg(unix)]
    std::fs::File::open(path.parent().context("missing result directory")?)?.sync_all()?;
    Ok(())
}

pub(super) fn save(session: &str, text: &str, shape: Option<&Value>) -> Result<Value> {
    Ok(describe(store_text(session, text)?, text, shape))
}

fn describe(handle: impl Into<Value>, text: &str, shape: Option<&Value>) -> Value {
    let mut descriptor = json!({
        "handle": handle.into(),
        "bytes": text.len(),
        "type": match shape {
            Some(Value::Object(_)) => "object",
            Some(Value::Array(_)) => "array",
            Some(Value::String(_)) | None => "text",
            Some(Value::Number(_)) => "number",
            Some(Value::Bool(_)) => "boolean",
            Some(Value::Null) => "null",
        },
        "preview": prefix(text, PREVIEW_BYTES),
    });
    if descriptor["type"] == "text" {
        let raw = text.as_bytes();
        let newlines = raw.iter().filter(|&&byte| byte == b'\n').count();
        add_text_preview(&mut descriptor, newlines, raw);
    }
    if let Some(value) = shape {
        if let Some(known) = keys(value) {
            descriptor["keys"] = json!(known);
        }
        if let Some(array) = value.as_array() {
            descriptor["length"] = json!(array.len());
            if let Some(known) = array.iter().take(8).find_map(keys) {
                descriptor["element_keys"] = json!(known);
            }
        }
    }
    descriptor
}

pub(super) fn stock_preview_bytes(original: &str, budget: usize) -> usize {
    if original.len() <= budget {
        original.len()
    } else {
        render(&describe(SAMPLE_HANDLE, original, None), budget).len()
    }
}

pub(super) fn plain_preview_is_larger(
    original: &str,
    budget: usize,
    family: crate::message::TokenFamily,
    digest_tokens: usize,
) -> bool {
    let baseline = render(&describe(SAMPLE_HANDLE, original, None), budget);
    digest_tokens < jcode_message_types::token_estimate::estimate_text(family, &baseline)
}

pub(super) fn save_native_context_original(session: &str, text: &str) -> Result<String> {
    let handle = store_text(session, text)?;
    let file = crate::session::open_result_artifact(session, &handle)?;
    ensure!(
        file.metadata()?.len() == text.len() as u64,
        "invalid stored result size"
    );
    Ok(handle)
}

pub(crate) fn save_shake_original(session: &str, text: &str) -> Result<String> {
    store_text(session, text)
}

fn store_text(session: &str, text: &str) -> Result<String> {
    let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
    publish(&path(session, &digest)?, text).context("cannot store tool result")?;
    Ok(format!("result:{digest}"))
}

pub(super) fn render(descriptor: &Value, bytes: usize) -> String {
    if let Some(text) = render_text(descriptor, bytes) {
        return text;
    }
    let notice = format!(
        "Result stored ({} bytes). Use read_result.\n",
        descriptor["bytes"]
    );
    let full = format!("{notice}{descriptor}");
    if full.len() <= bytes {
        return full;
    }
    let mut compact = descriptor.clone();
    if let Some(fields) = compact.as_object_mut() {
        for field in ["preview", "keys", "element_keys", "lines", "tail"] {
            fields.remove(field);
        }
    }
    let compact = format!("{notice}{compact}");
    if compact.len() <= bytes {
        return compact;
    }
    // Even an exhausted context needs the handle. Never invite replay of a call
    // that may have had side effects.
    format!(
        "Result stored ({} bytes): {}",
        descriptor["bytes"],
        descriptor["handle"].as_str().unwrap_or("")
    )
}

fn add_text_preview(descriptor: &mut Value, newlines: usize, end: &[u8]) {
    descriptor["lines"] = json!(newlines + usize::from(end.last().is_some_and(|&b| b != b'\n')));
    if end.len() >= TAIL_WINDOW {
        let window = &end[end.len() - TAIL_WINDOW..];
        if let Some(newline) = window[..window.len() - 1].iter().position(|&b| b == b'\n')
            && let Ok(tail) = std::str::from_utf8(&window[newline + 1..])
        {
            descriptor["tail"] = json!(tail);
        }
    }
}

fn display_fragment(text: &str) -> Cow<'_, str> {
    fn needs_escape(c: char) -> bool {
        c.is_control() && !matches!(c, '\n' | '\t')
    }
    if !text.contains(needs_escape) {
        return Cow::Borrowed(text);
    }
    let mut shown = String::with_capacity(text.len());
    for c in text.chars() {
        if needs_escape(c) {
            shown.extend(c.escape_default());
        } else {
            shown.push(c);
        }
    }
    Cow::Owned(shown)
}

fn render_text(descriptor: &Value, budget: usize) -> Option<String> {
    let head = descriptor["preview"].as_str()?;
    let handle = descriptor["handle"].as_str()?;
    let lines = descriptor["lines"].as_u64()?;
    let size = descriptor["bytes"].as_u64()?;
    let tail = descriptor["tail"].as_str().unwrap_or_default();
    let (head, tail) = if size > PREVIEW_BYTES as u64 && !tail.is_empty() {
        (prefix(head, PREVIEW_BYTES / 2), tail)
    } else {
        (head, "")
    };
    let head = if (head.len() as u64) < size {
        head.rfind('\n').map_or(head, |newline| &head[..=newline])
    } else {
        head
    };
    let notice = format!("Result stored ({size} bytes): {handle}");
    let omitted = size - (head.len() + tail.len()) as u64;
    let text = if omitted == 0 {
        format!("{notice}\n{}", display_fragment(head))
    } else {
        let (kind, offset) = if head.ends_with('\n') {
            ("lines", head.bytes().filter(|&b| b == b'\n').count())
        } else {
            ("bytes", head.len())
        };
        let gap = if tail.is_empty() { "" } else { "\n[…]\n" };
        format!(
            "{notice}\n{lines} lines, {omitted} bytes omitted. read_result select={{\"kind\":\"{kind}\",\"offset\":{offset}}}.\n{}{gap}{}",
            display_fragment(head),
            display_fragment(tail)
        )
    };
    if text.len() <= budget {
        Some(text)
    } else {
        let hint = format!("{notice}. Use read_result.");
        Some(if hint.len() <= budget { hint } else { notice })
    }
}

pub(super) fn spool(session: &str) -> Result<tempfile::NamedTempFile> {
    let dir = crate::session::tool_result_dir(session)?;
    private_dir(&dir)?;
    Ok(tempfile::NamedTempFile::new_in(&dir)?)
}

pub(super) fn save_spool(session: &str, mut spool: tempfile::NamedTempFile) -> Result<Value> {
    let bytes = spool.as_file().metadata()?.len();
    let mut buffer = [0; 8192];
    spool.seek(SeekFrom::Start(0))?;
    let mut hash = Sha256::new();
    let mut preview = Vec::new();
    let mut newlines = 0;
    loop {
        let count = spool.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
        newlines += buffer[..count]
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count();
        let take = count.min(PREVIEW_BYTES.saturating_sub(preview.len()));
        preview.extend_from_slice(&buffer[..take]);
    }
    let mut end = [0; TAIL_WINDOW];
    let take = bytes.min(TAIL_WINDOW as u64) as usize;
    spool.seek(SeekFrom::End(-(take as i64)))?;
    spool.read_exact(&mut end[..take])?;
    let digest = format!("{:x}", hash.finalize());
    publish_file(spool, &path(session, &digest)?)?;
    let preview = match std::str::from_utf8(&preview) {
        Ok(text) => text,
        Err(error) => std::str::from_utf8(&preview[..error.valid_up_to()])?,
    };
    let mut descriptor =
        json!({"handle":format!("result:{digest}"),"bytes":bytes,"type":"text","preview":preview});
    add_text_preview(&mut descriptor, newlines, &end[..take]);
    Ok(descriptor)
}

#[derive(Deserialize)]
struct Request {
    handle: String,
    select: Selection,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Selection {
    Bytes {
        offset: Option<u64>,
        limit: Option<usize>,
    },
    Lines {
        offset: Option<usize>,
        limit: Option<usize>,
    },
    Json {
        pointer: Option<String>,
        offset: Option<usize>,
        limit: Option<usize>,
        fields: Option<Vec<String>>,
    },
    Search {
        query: String,
        offset: Option<usize>,
        limit: Option<usize>,
    },
}

enum Row {
    Value(Value),
    Oversized,
}

fn page_rows(
    rows: impl IntoIterator<Item = Result<Row>>,
    limit: Option<usize>,
    offset: usize,
) -> Result<Value> {
    let mut page = Vec::new();
    let mut bytes = 0;
    let mut next = None;
    let limit = limit.unwrap_or(32).clamp(1, MAX_ROWS);
    for (i, row) in rows.into_iter().enumerate() {
        let row = row?;
        let size = match &row {
            Row::Value(row) => row.to_string().len() + 1,
            Row::Oversized => PAGE_BYTES + 1,
        };
        if i >= limit || bytes + size > PAGE_BYTES {
            if i == 0 {
                return Ok(
                    json!({"items": [], "oversized_at": offset, "next_offset": offset.saturating_add(1), "hint": "Read bytes for this item, or narrow the selection if it is JSON."}),
                );
            }
            next = Some(offset.saturating_add(i));
            break;
        }
        bytes += size;
        if let Row::Value(row) = row {
            page.push(row);
        }
    }
    Ok(json!({"items": page, "next_offset": next}))
}

fn line_page(mut reader: impl BufRead, offset: usize, limit: Option<usize>) -> Result<Value> {
    for _ in 0..offset {
        if reader.skip_until(b'\n')? == 0 {
            break;
        }
    }
    page_rows(
        std::iter::from_fn(|| read_bounded_line(&mut reader).transpose()),
        limit,
        offset,
    )
}

fn read_bounded_line(reader: &mut impl BufRead) -> Result<Option<Row>> {
    let mut line = Vec::new();
    let mut over_limit = false;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let newline = chunk.iter().position(|byte| *byte == b'\n');
        let size = newline.map_or(chunk.len(), |index| index + 1);
        if !over_limit && line.len() + size <= PAGE_BYTES {
            line.extend_from_slice(&chunk[..size]);
        } else {
            over_limit = true;
        }
        reader.consume(size);
        if newline.is_some() {
            break;
        }
    }
    if over_limit {
        Ok(Some(Row::Oversized))
    } else if line.is_empty() {
        Ok(None)
    } else {
        Ok(Some(Row::Value(Value::String(String::from_utf8(line)?))))
    }
}

fn search_page(
    reader: impl BufRead,
    query: &str,
    offset: usize,
    limit: Option<usize>,
) -> Result<Value> {
    ensure!(!query.is_empty(), "search query must not be empty");
    let mut skipped = 0;
    let rows = reader.lines().enumerate().filter_map(|(i, line)| {
        let line = match line {
            Ok(line) => line,
            Err(error) => return Some(Err(error.into())),
        };
        let start = line.find(query)?;
        if skipped < offset {
            skipped += 1;
            return None;
        }
        Some(Ok(Row::Value(json!({
            "line": i, "byte_in_line": start, "preview": prefix(&line[start..], 256),
        }))))
    });
    page_rows(rows, limit, offset)
}

fn project(value: &Value, fields: Option<&[String]>) -> Value {
    if let (Some(fields), Some(object)) = (fields, value.as_object()) {
        Value::Object(
            fields
                .iter()
                .filter_map(|key| Some((key.clone(), object.get(key)?.clone())))
                .collect(),
        )
    } else {
        value.clone()
    }
}

#[cfg(unix)]
#[path = "result_artifact/verification.rs"]
mod verification;

#[cfg(any(not(unix), test))]
#[path = "result_artifact/snapshot.rs"]
mod snapshot;

fn read(session: &str, request: Request) -> Result<Value> {
    let file = crate::session::open_result_artifact(session, &request.handle)
        .context("result not available in this session")?;
    let size = file.metadata()?.len();
    // Current size cannot tell us whether the original was digested.
    // Stream into a fixed buffer and reuse the verified identity on Unix.
    #[cfg(unix)]
    {
        verification::page(file, &request.handle, request.select, size)
    }
    #[cfg(not(unix))]
    {
        let verified = snapshot::open(file, session, &request.handle, size)?;
        let mut snapshot = verified
            .lock()
            .map_err(|_| anyhow::anyhow!("snapshot unavailable"))?;
        snapshot.rewind()?;
        read_selection(&mut *snapshot, size, request.select)
    }
}

fn verify_contents(
    file: &mut std::fs::File,
    handle: &str,
    size: u64,
    snapshot: &mut impl std::io::Write,
) -> Result<()> {
    let mut digest = Sha256::new();
    let mut input = file.take(size.saturating_add(1));
    let mut buffer = [0; 16 * 1024];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
        snapshot.write_all(&buffer[..n])?;
    }
    ensure!(
        input.limit() == 1 && format!("result:{:x}", digest.finalize()) == handle,
        "invalid result artifact content"
    );
    file.rewind()?;
    Ok(())
}

fn read_selection(mut file: impl Read + Seek, size: u64, select: Selection) -> Result<Value> {
    if let Selection::Bytes { offset, limit } = select {
        let offset = offset.unwrap_or(0).min(size);
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = Vec::new();
        file.take(limit.unwrap_or(4096).clamp(1, 4096) as u64)
            .read_to_end(&mut bytes)?;
        let end = offset + bytes.len() as u64;
        return Ok(
            json!({"encoding":"base64", "offset":offset, "bytes":bytes.len(), "data":STANDARD.encode(bytes), "next_offset": (end < size).then_some(end)}),
        );
    }
    match select {
        Selection::Bytes { .. } => unreachable!(),
        Selection::Lines { offset, limit } => {
            line_page(BufReader::new(file), offset.unwrap_or(0), limit)
        }
        Selection::Search {
            query,
            offset,
            limit,
        } => search_page(BufReader::new(file), &query, offset.unwrap_or(0), limit),
        Selection::Json {
            pointer,
            offset,
            limit,
            fields,
        } => {
            let mut text = String::new();
            file.read_to_string(&mut text)?;
            let json: Value = serde_json::from_str(&text).context("stored result is not JSON")?;
            let offset = offset.unwrap_or(0);
            let selected = json
                .pointer(pointer.as_deref().unwrap_or(""))
                .context("JSON pointer not found")?;
            if let Some(array) = selected.as_array() {
                page_rows(
                    array
                        .iter()
                        .skip(offset)
                        .map(|item| Ok(Row::Value(project(item, fields.as_deref())))),
                    limit,
                    offset,
                )
            } else {
                let result = project(selected, fields.as_deref());
                if result.to_string().len() > PAGE_BYTES {
                    return Ok(
                        json!({"oversized": true, "hint": "Narrow pointer or fields, or read bytes."}),
                    );
                }
                Ok(json!({"value": result}))
            }
        }
    }
}

pub(super) static READER: LazyLock<Arc<dyn Tool>> = LazyLock::new(|| Arc::new(ReadResultTool));

pub(super) struct ReadResultTool;

#[async_trait]
impl Tool for ReadResultTool {
    fn name(&self) -> &str {
        "read_result"
    }
    fn description(&self) -> &str {
        "Read a stored result by handle. Page bytes or lines, project JSON, or search text."
    }
    fn effect(&self, _: &Value, _: &ToolContext) -> ToolEffect {
        ToolEffect::HostRead
    }
    fn parameters_schema(&self) -> Value {
        json!({"type":"object", "required":["handle","select"], "properties":{
            "handle":{"type":"string"},
            "select":{"type":"object", "required":["kind"], "properties":{
                "kind":{"enum":["bytes","lines","json","search"],"type":"string"},
                "offset":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1},
                "pointer":{"type":"string","description":"JSON pointer; omitted means the root"},
                "fields":{"type":"array","items":{"type":"string"}},
                "query":{"type":"string"}
            }}
        }})
    }
    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        let request = serde_json::from_value(input)?;
        let result = tokio::task::spawn_blocking(move || read(&ctx.session_id, request)).await??;
        Ok(ToolOutput::new(result.to_string()).with_structured(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_result_can_be_read_back() {
        let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let session = format!("artifact-{}", uuid::Uuid::new_v4());
        let original = "recovered bytes 🚀";
        let descriptor = save(&session, original, None).unwrap();
        let result = read(
            &session,
            Request {
                handle: descriptor["handle"].as_str().unwrap().to_owned(),
                select: Selection::Bytes {
                    offset: None,
                    limit: None,
                },
            },
        )
        .unwrap();
        assert_eq!(
            STANDARD.decode(result["data"].as_str().unwrap()).unwrap(),
            original.as_bytes()
        );
    }

    #[test]
    fn publication_preserves_existing_bytes_and_reports_failures() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("session");
        let path = dir.join("digest");
        publish(&path, "original").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        publish(&path, "original").unwrap();
        assert!(publish(&path, "different").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"original");
        assert!(publish(&root.path().join("missing").join("child").join("x"), "x").is_ok());
        std::fs::write(root.path().join("blocked"), b"file").unwrap();
        assert!(publish(&root.path().join("blocked").join("x"), "x").is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            assert_eq!(
                std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            let link = dir.join("link");
            symlink(&path, &link).unwrap();
            assert!(publish(&link, "original").is_err());
            let linked_dir = root.path().join("linked-dir");
            symlink(&dir, &linked_dir).unwrap();
            assert!(publish(&linked_dir.join("other"), "x").is_err());
        }
    }

    struct PrefixOnly(&'static [u8]);

    impl Read for PrefixOnly {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if self.0.is_empty() {
                return Err(std::io::Error::other("unexpected read past page boundary"));
            }
            self.0.read(out)
        }
    }

    #[test]
    fn text_pages_stop_after_the_required_lookahead() {
        let line = line_page(BufReader::new(PrefixOnly(b"first\nsecond\n")), 0, Some(1)).unwrap();
        assert_eq!(line, json!({"items":["first\n"], "next_offset":1}));

        let search = search_page(
            BufReader::new(PrefixOnly(b"needle a\nneedle b\n")),
            "needle",
            0,
            Some(1),
        )
        .unwrap();
        assert_eq!(search["items"][0]["preview"], "needle a");
        assert_eq!(search["next_offset"], 1);
    }

    #[test]
    fn oversized_line_keeps_a_continuation_and_search_uses_match_offsets() {
        let blob = format!("first\n{}needle a\r\n\néñneedle b", "🚀".repeat(PAGE_BYTES));
        let first = line_page(blob.as_bytes(), 0, None).unwrap();
        assert_eq!(first, json!({"items":["first\n"], "next_offset":1}));
        let oversized = line_page(blob.as_bytes(), 1, None).unwrap();
        assert_eq!(oversized["oversized_at"], 1);
        assert_eq!(oversized["next_offset"], 2);
        let rest = line_page(blob.as_bytes(), 2, None).unwrap();
        assert_eq!(
            rest,
            json!({"items":["\n", "éñneedle b"], "next_offset":null})
        );

        let search = search_page(blob.as_bytes(), "needle", 1, Some(1)).unwrap();
        assert_eq!(
            search,
            json!({"items":[{"line":3,"byte_in_line":4,"preview":"needle b"}], "next_offset":null})
        );
    }
}
