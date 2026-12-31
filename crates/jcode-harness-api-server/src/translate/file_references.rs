use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use base64::Engine;
use jcode_harness_api::{
    DirectoryEntry, ErrorCode, FileReferenceKind as Kind, FileReferencePreview as Preview,
    FileReferenceResolution as Resolution,
};
use serde::Deserialize;

use super::{
    ApiEvent, BridgeState, DEFAULT_FILE_BYTES, MAX_FILE_BYTES, Outbound, ServerFrame, Value,
};

impl BridgeState {
    pub(super) fn file_preview_request(api_id: u64, req: &str, request: &Value) -> Vec<Outbound> {
        match req {
            "resolve_file_references" => {
                let session_id = request["session_id"].as_str().unwrap_or("");
                let Some(batch) = request["references"].as_array().filter(|batch| {
                    batch.len() <= jcode_harness_api::MAX_FILE_REFERENCES
                        && batch
                            .iter()
                            .all(|value| value.as_str().is_some_and(|s| s.len() <= 4096))
                }) else {
                    return Self::error_reply(
                        api_id,
                        ErrorCode::InvalidRequest,
                        "invalid file reference batch",
                    );
                };
                match Self::session_references(session_id) {
                    Ok(files) => vec![Outbound::Reply(ServerFrame::reply(
                        api_id,
                        ApiEvent::FileReferences {
                            session_id: session_id.to_owned(),
                            resolutions: batch
                                .iter()
                                .map(|value| files.resolve(value.as_str().unwrap_or("")))
                                .collect(),
                        },
                    ))],
                    Err((code, message)) => Self::error_reply(api_id, code, &message),
                }
            }
            "open_file_reference" => {
                let session_id = request["session_id"].as_str().unwrap_or("");
                let path = request["path"].as_str().unwrap_or("");
                match Self::session_references(session_id).and_then(|files| files.open(path)) {
                    Ok(preview) => vec![Outbound::Reply(ServerFrame::reply(
                        api_id,
                        ApiEvent::FileReferenceOpened {
                            session_id: session_id.to_owned(),
                            preview,
                        },
                    ))],
                    Err((code, message)) => Self::error_reply(api_id, code, &message),
                }
            }
            "read_file" => {
                let session_id = request["session_id"].as_str().unwrap_or("");
                let relative = request["path"].as_str().unwrap_or("");
                let max = request["max_bytes"]
                    .as_u64()
                    .unwrap_or(DEFAULT_FILE_BYTES)
                    .min(MAX_FILE_BYTES);
                match Self::read_session_file(session_id, relative, max) {
                    Ok((content, size, truncated)) => vec![Outbound::Reply(ServerFrame::reply(
                        api_id,
                        ApiEvent::FileContent {
                            session_id: session_id.to_string(),
                            path: relative.to_string(),
                            content,
                            size,
                            truncated,
                        },
                    ))],
                    Err((code, message)) => Self::error_reply(api_id, code, &message),
                }
            }
            _ => unreachable!("not a file preview request"),
        }
    }
}

pub(super) const MAX_RECORD_BYTES: u64 = 32 * 1024 * 1024;
const MAX_PREVIEW_BYTES: u64 = 8 * 1024 * 1024;
const MAX_DIRECTORY_ENTRIES: usize = 256;

#[derive(Deserialize)]
struct Record {
    #[serde(default, alias = "append_messages")]
    messages: Vec<Message>,
}

#[derive(Deserialize)]
struct Message {
    content: Vec<Block>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block {
    ToolUse {
        id: String,
        name: String,
        input: FileInput,
    },
    ToolResult {
        tool_use_id: String,
        is_error: Option<bool>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct FileInput {
    #[serde(default)]
    file_path: Option<serde_json::Value>,
}

#[derive(Default)]
struct TouchedPaths {
    files: BTreeSet<PathBuf>,
    directories: BTreeSet<PathBuf>,
}

impl TouchedPaths {
    fn load(record: &Path, home: Option<&Path>) -> Self {
        let snapshot = snapshot_record(record);
        let journal = journal_tail(&record.with_extension("journal.jsonl"));
        let records = snapshot
            .into_iter()
            .chain(journal.into_iter().flat_map(|journal| {
                journal
                    .lines()
                    .map_while(Result::ok)
                    .flat_map(|line| serde_json::from_str::<Record>(&line))
            }));
        Self::from_records(records, home)
    }

    fn from_records(records: impl Iterator<Item = Record>, home: Option<&Path>) -> Self {
        let mut touched = Self::default();
        let mut calls = HashMap::new();
        for block in records
            .flat_map(|record| record.messages)
            .flat_map(|message| message.content)
        {
            match block {
                Block::ToolUse { id, name, input }
                    if matches!(name.as_str(), "read" | "write" | "edit") =>
                {
                    let Some(serde_json::Value::String(raw)) = input.file_path else {
                        continue;
                    };
                    // A relative historical tool input has no recorded tool cwd. It is not
                    // evidence for opening a file outside the current workspace.
                    if let Some(path) = explicit_path(&raw, home) {
                        calls.insert(id, path);
                    }
                }
                Block::ToolResult {
                    tool_use_id,
                    is_error,
                } => {
                    if let Some(path) = calls
                        .remove(&tool_use_id)
                        .filter(|_| is_error != Some(true))
                        && let Ok(canonical) = path.canonicalize()
                        && canonical == path
                        && canonical.is_file()
                    {
                        if let Some(parent) = canonical.parent() {
                            touched.directories.insert(parent.to_path_buf());
                        }
                        touched.files.insert(canonical);
                    }
                }
                _ => {}
            }
        }
        touched
    }

    fn contains(&self, path: &Path) -> bool {
        self.files.contains(path) || self.directories.contains(path)
    }
}

fn snapshot_record(path: &Path) -> std::io::Result<Record> {
    let file = std::fs::File::open(path)?;
    if file.metadata()?.len() > MAX_RECORD_BYTES {
        return Err(std::io::Error::other(
            "transcript exceeds file reference budget",
        ));
    }
    serde_json::from_reader(BufReader::new(file.take(MAX_RECORD_BYTES)))
        .map_err(std::io::Error::other)
}

fn journal_tail(path: &Path) -> std::io::Result<std::io::Take<BufReader<std::fs::File>>> {
    let mut journal = BufReader::new(std::fs::File::open(path)?);
    let length = journal.get_ref().metadata()?.len();
    let offset = length.saturating_sub(MAX_RECORD_BYTES);
    journal.seek(SeekFrom::Start(offset))?;
    let mut tail = journal.take(length - offset);
    if offset > 0 {
        tail.skip_until(b'\n')?;
    }
    Ok(tail)
}

pub(super) struct SessionFiles {
    root: PathBuf,
    home: Option<PathBuf>,
    touched: TouchedPaths,
}

fn unavailable() -> (ErrorCode, String) {
    (ErrorCode::InvalidRequest, "This file or folder is no longer available to the session. Copy its path or ask the agent to read it and provide its full path.".into())
}

fn explicit_path(raw: &str, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(relative) = raw.strip_prefix("~/") {
        Some(home?.join(relative))
    } else {
        let path = Path::new(raw);
        path.is_absolute().then(|| path.to_path_buf())
    }
}

fn image_media_type(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

impl BridgeState {
    fn session_references(session_id: &str) -> Result<SessionFiles, (ErrorCode, String)> {
        let root = Self::session_root(session_id).map_err(|(code, _)| {
            (code, "The session working directory is unavailable. Reopen the session or ask the agent for the file's location.".into())
        })?;
        let home = jcode_env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(PathBuf::from);
        let touched = if let Some(record) = Self::session_record_path(session_id) {
            TouchedPaths::load(&record, home.as_deref())
        } else {
            TouchedPaths::default()
        };
        Ok(SessionFiles {
            root,
            home,
            touched,
        })
    }
}

impl SessionFiles {
    fn authorized(&self, path: &Path) -> Option<PathBuf> {
        let Ok(canonical) = path.canonicalize() else {
            return None;
        };
        (canonical.starts_with(&self.root) || self.touched.contains(&canonical))
            .then_some(canonical)
    }

    pub(super) fn resolve(&self, raw: &str) -> Resolution {
        if raw.is_empty() || raw.chars().any(char::is_control) || raw.contains("://") {
            return Resolution::Missing;
        }
        let (raw, line) = raw
            .rsplit_once(':')
            .and_then(|(path, line)| {
                let Ok(line) = line.parse::<usize>() else {
                    return None;
                };
                (line > 0 && !path.is_empty()).then_some((path, Some(line)))
            })
            .unwrap_or((raw, None));
        let wants_directory = raw.ends_with('/') || (cfg!(windows) && raw.ends_with('\\'));
        let path = Path::new(raw);
        let candidates = if path.is_absolute() || raw.starts_with("~/") {
            explicit_path(raw, self.home.as_deref())
                .and_then(|path| self.authorized(&path))
                .into_iter()
                .collect()
        } else {
            let mut candidates: BTreeSet<_> =
                self.authorized(&self.root.join(path)).into_iter().collect();
            // Explicit ./ and ../ stay anchored to the workspace. An unanchored
            // path can also name a unique workspace-external tool result.
            if path
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            {
                for touched in self.touched.files.iter().chain(&self.touched.directories) {
                    if touched.ends_with(path) {
                        candidates.insert(touched.clone());
                    }
                }
            }
            candidates
        };
        let mut matches = candidates.into_iter().filter_map(|path| {
            let Ok(metadata) = path.metadata() else {
                return None;
            };
            let kind = if metadata.is_dir() && line.is_none() {
                Kind::Directory
            } else if metadata.is_file() && !wants_directory {
                if image_media_type(&path).is_some() {
                    if line.is_some() {
                        return None;
                    }
                    Kind::Image
                } else {
                    Kind::Text
                }
            } else {
                return None;
            };
            let Ok(path) = path.into_os_string().into_string() else {
                return None;
            };
            Some(Resolution::Found { path, kind, line })
        });
        match (matches.next(), matches.next()) {
            (Some(_), Some(_)) => Resolution::Ambiguous,
            (Some(reference), None) => reference,
            _ => Resolution::Missing,
        }
    }

    pub(super) fn open(&self, path: &str) -> Result<Preview, (ErrorCode, String)> {
        let path = Path::new(path);
        if !path.is_absolute() {
            return Err(unavailable());
        }
        let path = self.authorized(path).ok_or_else(unavailable)?;
        let metadata = path.metadata().map_err(|_| unavailable())?;
        if metadata.is_dir() {
            return self.open_directory(&path);
        }
        if !metadata.is_file() {
            return Err(unavailable());
        }
        let too_large = || {
            (
                ErrorCode::InvalidRequest,
                "This file is too large to preview. Copy its path to open it on the session host."
                    .into(),
            )
        };
        if metadata.len() > MAX_PREVIEW_BYTES {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        std::fs::File::open(&path)
            .and_then(|file| file.take(MAX_PREVIEW_BYTES + 1).read_to_end(&mut bytes))
            .map_err(|_| unavailable())?;
        if bytes.len() as u64 > MAX_PREVIEW_BYTES {
            return Err(too_large());
        }
        if let Some(media_type) = image_media_type(&path) {
            return Ok(Preview::Image {
                media_type: media_type.into(),
                data: base64::engine::general_purpose::STANDARD.encode(bytes),
            });
        }
        let content = String::from_utf8(bytes).map_err(|_| (ErrorCode::InvalidRequest, "This file is not UTF-8 text or a supported image. Copy its path to open it on the session host.".into()))?;
        Ok(Preview::Text { content })
    }

    fn open_directory(&self, path: &Path) -> Result<Preview, (ErrorCode, String)> {
        let mut entries = Vec::new();
        let mut truncated = false;
        if path.starts_with(&self.root) {
            for (index, entry) in std::fs::read_dir(path)
                .map_err(|_| unavailable())?
                .enumerate()
            {
                if index == MAX_DIRECTORY_ENTRIES {
                    truncated = true;
                    break;
                }
                let Ok(entry) = entry else { continue };
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if (kind.is_dir() || kind.is_file())
                    && let Ok(path) = entry.file_name().into_string()
                {
                    entries.push(DirectoryEntry {
                        path,
                        is_dir: kind.is_dir(),
                    });
                }
            }
        } else {
            // Observing a file outside the workspace does not grant access to its neighbors.
            for file in self
                .touched
                .files
                .iter()
                .filter(|file| file.parent() == Some(path))
            {
                if entries.len() == MAX_DIRECTORY_ENTRIES {
                    truncated = true;
                    break;
                }
                if let Some(path) = file.file_name().and_then(|name| name.to_str()) {
                    entries.push(DirectoryEntry {
                        path: path.to_owned(),
                        is_dir: false,
                    });
                }
            }
        }
        entries.sort_unstable_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.path.cmp(&b.path)));
        Ok(Preview::Directory { entries, truncated })
    }
}
