//! Owner-scoped image occurrences, separate from the content-addressed bytes.
use super::images::{SessionImage, SessionImageInfo, image_blobs};
use crate::session::{
    ContentBlock, Role, Session, session_journal_path_from_snapshot, session_path,
};
use crate::storage;
use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use std::time::SystemTime;

// Cursor forwards at most 8 images per request (its MAX_ATTACHED_IMAGES).
// Leave room for an earlier image, rather than filling that quota in one DM.
const MAX_FORWARDED_IMAGES: usize = 7;

#[cfg(all(test, unix))]
#[path = "image_catalog_tests.rs"]
mod tests;

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ImageOrigin {
    OwnerPaste,
    ToolResult,
    Forwarded {
        image_id: String,
        session_id: Option<String>,
    },
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ImageOccurrence {
    #[serde(flatten)]
    pub info: SessionImageInfo,
    pub session_id: String,
    pub role: Role,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bytes: usize,
    pub origin: ImageOrigin,
    pub snippet: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    occurrence: ImageOccurrence,
    blob: Option<String>,
    // Required so caches written before alias support are rebuilt on read.
    aliases: Vec<String>,
}

impl Entry {
    fn ids(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.occurrence.info.image_id.as_str())
            .chain(self.aliases.iter().map(String::as_str))
    }
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct FileStamp {
    modified: SystemTime,
    bytes: u64,
}

impl FileStamp {
    fn read(path: &Path) -> std::io::Result<Option<Self>> {
        match path.metadata() {
            Ok(meta) => Ok(Some(Self {
                modified: meta.modified()?,
                bytes: meta.len(),
            })),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    snapshot: FileStamp,
    journal: Option<FileStamp>,
}

impl Stamp {
    fn read(path: &Path) -> std::io::Result<Option<Self>> {
        let Some(snapshot) = FileStamp::read(path)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            snapshot,
            journal: FileStamp::read(&session_journal_path_from_snapshot(path))?,
        }))
    }
}

#[derive(Serialize, Deserialize)]
struct Shard {
    stamp: Stamp,
    entries: Vec<Entry>,
}

fn shard(session_id: &str) -> Result<Vec<Entry>> {
    let snapshot = session_path(session_id)?;
    let Some(stamp) = Stamp::read(&snapshot)? else {
        return Ok(Vec::new());
    };
    let cache = snapshot.with_extension("image-index-v1");
    if let Ok(cached) = storage::read_json::<Shard>(&cache)
        && cached.stamp == stamp
    {
        return Ok(cached.entries);
    }
    let session = Session::load_for_image_catalog(session_id)?;
    if session.is_ephemeral() || session.id() != session_id {
        return Ok(Vec::new());
    }
    let entries = session
        .image_index()
        .entries
        .into_iter()
        .filter_map(|index| {
            let message = session.message_at(index.info.message_index)?;
            let block = message.content.get(index.block_index)?;
            let payload = super::images::read_image_block(&index.info.image_id, block)?;
            let bytes = match STANDARD.decode(&payload) {
                Ok(bytes) => bytes,
                Err(error) => {
                    crate::logging::debug(&format!(
                        "Invalid base64 for session image {}: {error}",
                        index.info.image_id
                    ));
                    return None;
                }
            };
            let dimensions = image::ImageReader::new(Cursor::new(&bytes))
                .with_guessed_format()
                .map_err(image::ImageError::IoError)
                .and_then(image::ImageReader::into_dimensions)
                .map_or_else(
                    |error| {
                        crate::logging::debug(&format!(
                            "Unknown dimensions for session image {}: {error}",
                            index.info.image_id
                        ));
                        None
                    },
                    Some,
                );
            let blob = Some(match block {
                ContentBlock::Image { data, .. } if image_blobs::is_reference(data) => data.clone(),
                _ => image_blobs::reference(&bytes),
            });
            let source = index.block_index.checked_sub(1).and_then(|previous| {
                let ContentBlock::Text { text, .. } = message.content.get(previous)? else {
                    return None;
                };
                trailing_marker(text)
                    .filter(|id| *id != index.info.image_id)
                    .map(str::to_owned)
            });
            let tool_result = message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolResult { .. }));
            let origin = match source {
                Some(image_id) if !tool_result => ImageOrigin::Forwarded {
                    image_id,
                    session_id: None,
                },
                _ if tool_result || message.role != Role::User => ImageOrigin::ToolResult,
                _ => ImageOrigin::OwnerPaste,
            };
            let snippet = message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text, .. }
                        if !super::images::is_image_annotation(text)
                            && !super::images::is_archive_marker(text) =>
                    {
                        Some(text.as_str())
                    }
                    ContentBlock::ToolResult { content, .. } => Some(content.as_str()),
                    _ => None,
                })
                .flat_map(str::chars)
                .take(512)
                .collect();
            Some(Entry {
                occurrence: ImageOccurrence {
                    info: index.info,
                    session_id: session_id.to_owned(),
                    role: message.role.clone(),
                    width: dimensions.map(|d| d.0),
                    height: dimensions.map(|d| d.1),
                    bytes: bytes.len(),
                    origin,
                    snippet,
                },
                blob,
                aliases: index.aliases,
            })
        })
        .collect();
    // A concurrent append invalidates the snapshot we just scanned. Never
    // publish the old rows with the new stamp.
    if Stamp::read(&snapshot)?.as_ref() == Some(&stamp) {
        let cached = Shard { stamp, entries };
        if let Err(error) = storage::write_json_secret_cache(&cache, &cached) {
            crate::logging::debug(&format!(
                "Could not cache image catalog for {session_id}: {error:#}"
            ));
        }
        return Ok(cached.entries);
    }
    Ok(entries)
}

// Local daemon sessions are unqualified. The hosted gateway uses
// `<tenant>::<session>` IDs in the same root. Never mix those namespaces.
fn owner(session_id: &str) -> Option<&str> {
    session_id.split_once("::").map(|(tenant, _)| tenant)
}

fn all_entries(requester: &str) -> Result<Vec<Entry>> {
    let requester_owner = owner(requester);
    let directory = storage::jcode_dir()?.join("sessions");
    let files = match std::fs::read_dir(directory) {
        Ok(files) => files,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut entries = Vec::new();
    for file in files {
        let file = file?;
        if !file.file_type()?.is_file() {
            continue;
        }
        let path = file.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(session_id) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if owner(session_id) != requester_owner {
            continue;
        }
        match shard(session_id) {
            Ok(rows) => entries.extend(rows),
            Err(error) => crate::logging::debug(&format!(
                "Could not list images for {session_id}: {error:#}"
            )),
        }
    }
    Ok(entries)
}

pub fn search(
    requester: &str,
    session_id: Option<&str>,
    query: Option<&str>,
    after: Option<DateTime<Utc>>,
    before: Option<DateTime<Utc>>,
    limit: usize,
) -> Result<Vec<ImageOccurrence>> {
    let entries = all_entries(requester)?;
    let sessions: HashMap<_, _> = entries
        .iter()
        .flat_map(|entry| {
            entry
                .ids()
                .map(|id| (id.to_owned(), entry.occurrence.session_id.clone()))
        })
        .collect();
    let query = query.map(str::to_lowercase);
    let mut matches = Vec::new();
    for entry in entries {
        let mut row = entry.occurrence;
        if session_id.is_some_and(|id| row.session_id != id)
            || after.is_some_and(|after| row.info.timestamp.is_none_or(|time| time < after))
            || before.is_some_and(|before| row.info.timestamp.is_none_or(|time| time > before))
            || query
                .as_ref()
                .is_some_and(|query| !row.snippet.to_lowercase().contains(query))
        {
            continue;
        }
        if let ImageOrigin::Forwarded {
            image_id,
            session_id,
        } = &mut row.origin
        {
            *session_id = sessions.get(image_id).cloned();
        }
        matches.push(row);
    }
    matches.sort_by(|left, right| {
        right
            .info
            .timestamp
            .cmp(&left.info.timestamp)
            .then_with(|| left.info.image_id.cmp(&right.info.image_id))
    });
    matches.truncate(limit);
    Ok(matches)
}

fn load_entry(entry: &Entry) -> Result<SessionImage> {
    let row = &entry.occurrence;
    if let Some(blob) = &entry.blob
        && let Ok(data) = image_blobs::resolve(blob)
    {
        return Ok(SessionImage {
            info: row.info.clone(),
            data,
        });
    }
    let session = Session::load_for_image_catalog(&row.session_id)?;
    session.session_image(&row.info.image_id).with_context(|| {
        format!(
            "session image has no accessible bytes in {}",
            session_path(&row.session_id).map_or_else(
                |_| row.session_id.clone(),
                |path| path.display().to_string(),
            )
        )
    })
}

pub fn read_local(session_id: &str, selector: &str) -> Result<Option<SessionImage>> {
    Ok(Session::load_for_image_catalog(session_id)?.session_image(selector))
}

pub fn read(requester: &str, id: &str) -> Result<SessionImage> {
    anyhow::ensure!(is_image_id(id), "Invalid session image ID: {id}");
    let entry = all_entries(requester)?
        .into_iter()
        .find(|entry| entry.ids().any(|candidate| candidate == id))
        .with_context(|| format!("Unknown or inaccessible session image {id}"))?;
    load_entry(&entry).with_context(|| format!("Session image {id} is inaccessible"))
}

pub fn is_image_id(id: &str) -> bool {
    id.strip_prefix("img_")
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

struct Marker<'a> {
    start: usize,
    end: usize,
    id: &'a str,
}

fn markers(text: &str) -> impl Iterator<Item = Marker<'_>> {
    parse_markers(text).filter_map(Result::ok)
}

// Reserve `[#img_` and the composer's `[#image` followed by whitespace or
// `]`. An image marker must close on the same line and contain a stable ID.
// Markdown code and every other `[#` occurrence are literal.
fn parse_markers(text: &str) -> impl Iterator<Item = Result<Marker<'_>>> {
    use pulldown_cmark::{Event, Parser, Tag};
    let mut code = text.contains("[#").then(|| {
        Parser::new(text)
            .into_offset_iter()
            .filter_map(|(event, span)| match event {
                Event::Start(Tag::CodeBlock(_)) | Event::Code(_) => Some(span),
                _ => None,
            })
            .peekable()
    });
    text.match_indices("[#").filter_map(move |(start, _)| {
        let rest = &text[start + 2..];
        let candidate = rest.starts_with("img_")
            || rest.strip_prefix("image").is_some_and(|rest| {
                rest.starts_with(|ch: char| ch.is_ascii_whitespace() || ch == ']')
                    || rest.is_empty()
            });
        if !candidate {
            return None;
        }
        if let Some(code) = code.as_mut() {
            while code.peek().is_some_and(|span| span.end <= start) {
                code.next();
            }
            if code.peek().is_some_and(|span| span.contains(&start)) {
                return None;
            }
        }
        let token = rest.split_once(['\n', '\r']).map_or(rest, |(line, _)| line);
        match token.split_once(']') {
            Some((id, _)) if is_image_id(id) => Some(Ok(Marker {
                start,
                end: start + id.len() + 3,
                id,
            })),
            _ => {
                let token = token.find(']').map_or(token, |end| &token[..=end]);
                let token: String = token.chars().take(64).collect();
                Some(Err(anyhow::anyhow!(
                    "Invalid session image marker [#{token}. Use [#img_<32 hex digits>] with an ID from session_search."
                )))
            }
        }
    })
}

/// Rewrite source markers to this transcript's stable occurrence IDs without
/// changing their order or touching lookalike prose.
pub fn reanchor_markers(text: &str, ids: &[String]) -> Option<String> {
    if ids.is_empty() || markers(text).count() != ids.len() {
        return None;
    }
    let mut anchored = String::with_capacity(text.len());
    let mut previous = 0;
    for (marker, id) in markers(text).zip(ids) {
        anchored.push_str(&text[previous..marker.start]);
        anchored.push_str(&format!("[#{id}]"));
        previous = marker.end;
    }
    anchored.push_str(&text[previous..]);
    Some(anchored)
}

pub(in crate::session) fn trailing_marker(text: &str) -> Option<&str> {
    markers(text)
        .last()
        .filter(|marker| marker.end == text.len())
        .map(|marker| marker.id)
}

pub fn contains_markers(text: &str) -> bool {
    markers(text).next().is_some()
}

/// Keep the reference name when a generated summary repeats an already attached image.
pub fn describe_markers(text: &str) -> String {
    let mut description = String::new();
    let mut previous = 0;
    for marker in markers(text) {
        description.push_str(&text[previous..marker.start]);
        description.push_str(marker.id);
        previous = marker.end;
    }
    description.push_str(&text[previous..]);
    description
}

/// Resolve explicit markers before acknowledging a send. The queued body itself
/// stays small and keeps the same durable text protocol.
pub async fn validate_forwarding(requester: &str, text: &str) -> Result<()> {
    if parse_markers(text).next().transpose()?.is_none() {
        return Ok(());
    }
    let requester = requester.to_owned();
    let text = text.to_owned();
    tokio::task::spawn_blocking(move || compose(&requester, &text).map(|_| ())).await?
}

/// Return real model blocks at each explicit marker. The marker stays in the
/// text for the model, and preserves the source occurrence on disk.
pub fn compose(requester: &str, text: &str) -> Result<Option<Vec<ContentBlock>>> {
    let markers = parse_markers(text).collect::<Result<Vec<_>>>()?;
    if markers.is_empty() {
        return Ok(None);
    }
    anyhow::ensure!(
        markers.len() <= MAX_FORWARDED_IMAGES,
        "At most {MAX_FORWARDED_IMAGES} images can be forwarded in one message. Found {} image markers.",
        markers.len(),
    );
    let entries = all_entries(requester)?;
    let mut blocks = Vec::new();
    let mut previous = 0;
    for marker in markers {
        let entry = entries
            .iter()
            .find(|entry| entry.ids().any(|id| id == marker.id))
            .with_context(|| format!("Unknown or inaccessible session image {}", marker.id))?;
        let image = load_entry(entry)
            .with_context(|| format!("Session image {} is inaccessible", marker.id))?;
        let (media_type, data) =
            crate::image_normalize::fit_base64_image_for_model(image.info.media_type, image.data);
        anyhow::ensure!(
            !data.is_empty()
                && data.len() <= crate::image_normalize::MODEL_IMAGE_MAX_BYTES.div_ceil(3) * 4,
            "Session image {} could not be sized for forwarding. Resize it or send a smaller image.",
            marker.id,
        );
        blocks.push(ContentBlock::Text {
            text: text[previous..marker.end].to_owned(),
            cache_control: None,
        });
        blocks.push(ContentBlock::Image { media_type, data });
        previous = marker.end;
    }
    if previous < text.len() {
        blocks.push(ContentBlock::Text {
            text: text[previous..].to_owned(),
            cache_control: None,
        });
    }
    Ok(Some(blocks))
}
