use super::{Tool, ToolContext, ToolEffect, ToolOutput};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub(super) const INLINE_BYTES: usize = 16 * 1024;
const PAGE_BYTES: usize = 8 * 1024;
const MAX_ROWS: usize = 256;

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
    if path.try_exists()? {
        return Ok(());
    }
    let dir = path.parent().context("missing result directory")?;
    std::fs::create_dir_all(dir)?;
    let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
    temporary.write_all(text.as_bytes())?;
    match temporary.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.error.into()),
    }
}

pub(super) fn save(session: &str, text: &str, shape: Option<&Value>) -> Result<Value> {
    let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
    publish(&path(session, &digest)?, text).context("cannot store tool result")?;
    let mut descriptor = json!({
        "handle": format!("result:{digest}"),
        "bytes": text.len(),
        "type": match shape {
            Some(Value::Object(_)) => "object",
            Some(Value::Array(_)) => "array",
            Some(Value::String(_)) | None => "text",
            Some(Value::Number(_)) => "number",
            Some(Value::Bool(_)) => "boolean",
            Some(Value::Null) => "null",
        },
        "preview": prefix(text, 384),
    });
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
    Ok(descriptor)
}

pub(super) fn render(descriptor: &Value, bytes: usize) -> String {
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
        for field in ["preview", "keys", "element_keys"] {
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
        descriptor["handle"].as_str().unwrap_or_default()
    )
}

pub(super) fn spool(session: &str) -> Result<tempfile::NamedTempFile> {
    let dir = crate::session::tool_result_dir(session)?;
    std::fs::create_dir_all(&dir)?;
    Ok(tempfile::NamedTempFile::new_in(&dir)?)
}

pub(super) fn save_spool(session: &str, mut spool: tempfile::NamedTempFile) -> Result<Value> {
    let bytes = spool.as_file().metadata()?.len();
    let mut buffer = [0; 8192];
    spool.seek(SeekFrom::Start(0))?;
    let mut hash = Sha256::new();
    let mut preview = Vec::new();
    loop {
        let count = spool.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
        let take = count.min(384usize.saturating_sub(preview.len()));
        preview.extend_from_slice(&buffer[..take]);
    }
    let digest = format!("{:x}", hash.finalize());
    match spool.persist_noclobber(path(session, &digest)?) {
        Ok(_) => {}
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.error.into()),
    }
    let preview = match std::str::from_utf8(&preview) {
        Ok(text) => text,
        Err(error) => std::str::from_utf8(&preview[..error.valid_up_to()])?,
    };
    Ok(json!({"handle":format!("result:{digest}"),"bytes":bytes,"type":"text","preview":preview}))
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

fn page_rows(rows: impl IntoIterator<Item = Value>, limit: Option<usize>, offset: usize) -> Value {
    let mut page = Vec::new();
    let mut bytes = 0;
    let mut next = None;
    for (i, row) in rows.into_iter().enumerate() {
        let size = row.to_string().len() + 1;
        if i >= limit.unwrap_or(32).clamp(1, MAX_ROWS) || bytes + size > PAGE_BYTES {
            if i == 0 {
                return json!({"items": [], "oversized_at": offset, "next_offset": offset.saturating_add(1), "hint": "Narrow the JSON pointer or read bytes for this item."});
            }
            next = Some(offset.saturating_add(i));
            break;
        }
        bytes += size;
        page.push(row);
    }
    json!({"items": page, "next_offset": next})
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

fn read(session: &str, request: Request) -> Result<Value> {
    let digest = request
        .handle
        .strip_prefix("result:")
        .context("expected a result: handle")?;
    let mut file = std::fs::File::open(path(session, digest)?)
        .context("result not available in this session")?;
    if let Selection::Bytes { offset, limit } = request.select {
        let size = file.metadata()?.len();
        let offset = offset.unwrap_or_default().min(size);
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = Vec::new();
        file.take(limit.unwrap_or(4096).clamp(1, 4096) as u64)
            .read_to_end(&mut bytes)?;
        let end = offset + bytes.len() as u64;
        return Ok(
            json!({"encoding":"base64", "offset":offset, "bytes":bytes.len(), "data":STANDARD.encode(bytes), "next_offset": (end < size).then_some(end)}),
        );
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    match request.select {
        Selection::Bytes { .. } => unreachable!(),
        Selection::Lines { offset, limit } => {
            let offset = offset.unwrap_or_default();
            Ok(page_rows(
                text.split_inclusive('\n')
                    .skip(offset)
                    .map(|line| json!(line)),
                limit,
                offset,
            ))
        }
        Selection::Search {
            query,
            offset,
            limit,
        } => {
            let offset = offset.unwrap_or_default();
            ensure!(!query.is_empty(), "search query must not be empty");
            let rows = text.lines().enumerate().filter_map(|(i, line)| {
                let start = line.find(&query)?;
                Some(json!({"line":i,"byte_in_line":start,"preview":prefix(&line[start..], 256)}))
            }).skip(offset);
            Ok(page_rows(rows, limit, offset))
        }
        Selection::Json {
            pointer,
            offset,
            limit,
            fields,
        } => {
            let json: Value = serde_json::from_str(&text).context("stored result is not JSON")?;
            let offset = offset.unwrap_or_default();
            let selected = json
                .pointer(pointer.as_deref().unwrap_or_default())
                .context("JSON pointer not found")?;
            if let Some(array) = selected.as_array() {
                Ok(page_rows(
                    array
                        .iter()
                        .skip(offset)
                        .map(|item| project(item, fields.as_deref())),
                    limit,
                    offset,
                ))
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

pub(super) struct ReadResultTool;

#[async_trait]
impl Tool for ReadResultTool {
    fn name(&self) -> &str {
        "read_result"
    }
    fn description(&self) -> &str {
        "Read a result: handle from this session. Page exact bytes (base64) or lines, select a JSON pointer and project fields, or search text. Offsets are zero-based."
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
