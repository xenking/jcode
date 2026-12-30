//! Metadata-only observation of the synthetic native-context benchmark.

use std::{
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

#[cfg(unix)]
use std::{
    fs::OpenOptions,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
};

use jcode_base::compaction::native_proof::observed;
use jcode_provider_anthropic::ApiToolParam;
use jcode_provider_core::request_compression::CompressionMode;

use super::*;

const LIMIT: u64 = 8 * 1024 * 1024;
const SENTINEL: &str = "native-proof.json";
const OUTPUT: &str = "native-proof.jsonl";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Setup {
    key: String,
    markers: Vec<String>,
}

pub(super) struct Proof {
    home: PathBuf,
    key: Uuid,
    markers: Vec<String>,
    pub(super) control: Option<ApiRequest>,
}

impl Proof {
    pub(super) fn enabled() -> bool {
        jcode_env::var_os("JCODE_NATIVE_PROOF").is_some_and(|value| value == "1")
    }

    pub(super) fn load(
        is_oauth: bool,
        proxied: bool,
        tenant: bool,
        compression: CompressionMode,
    ) -> Option<Self> {
        if !is_oauth || proxied || tenant || compression != CompressionMode::Off {
            return None;
        }
        if ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
            .iter()
            .any(|name| jcode_env::var_os(name).is_some_and(|value| !value.is_empty()))
        {
            return None;
        }

        let home = PathBuf::from(jcode_env::var_os("JCODE_HOME")?);
        let home = isolated_home(&home)?;
        let mut bytes = Vec::new();
        let mut file = open_private(&home.join(SENTINEL), false)?.take(4097);
        observed("read observation setup", file.read_to_end(&mut bytes))?;
        if bytes.len() > 4096 {
            return None;
        }

        let setup: Setup = observed("parse observation JSON", serde_json::from_slice(&bytes))?;
        let key = observed("validate observer key", Uuid::parse_str(&setup.key))?;
        if key.get_version() != Some(uuid::Version::Random)
            || !(1..=24).contains(&setup.markers.len())
            || setup.markers.iter().enumerate().any(|(index, marker)| {
                !(16..=96).contains(&marker.len())
                    || !marker.starts_with("JCODE_PROOF_")
                    || !marker.bytes().all(|byte| {
                        byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_'
                    })
                    || setup.markers[..index]
                        .iter()
                        .any(|other| other.contains(marker) || marker.contains(other))
            })
        {
            return None;
        }
        Some(Self {
            home,
            key,
            markers: setup.markers,
            control: None,
        })
    }

    pub(super) fn request(
        &self,
        builder: &reqwest::RequestBuilder,
        request: &ApiRequest,
        first_attempt: bool,
    ) -> Option<Uuid> {
        let prepared = observed("inspect prepared request", builder.try_clone()?.build())?;
        let wire = prepared.body()?.as_bytes()?;
        if wire.len() as u64 > LIMIT {
            return None;
        }
        let wire_counts = self.counts(observed(
            "validate request encoding",
            std::str::from_utf8(wire),
        )?);
        if wire_counts.iter().all(|&count| count == 0) {
            return None;
        }

        let logical = observed("measure messages", serde_json::to_vec(&request.messages))?;
        let mut logical_counts = vec![0; self.markers.len()];
        let mut messages = Vec::with_capacity(request.messages.len());
        let mut folds = Vec::new();
        let mut pending_folds = std::collections::HashMap::new();
        for message in &request.messages {
            let bytes = observed("measure message", serde_json::to_vec(message))?;
            let mut value: Value =
                observed("parse observation JSON", serde_json::from_slice(&bytes))?;
            let mut metadata = self.measure_message(
                &value,
                &bytes,
                &mut pending_folds,
                &mut folds,
                &mut logical_counts,
            );
            if let Some(content) = value["content"].as_array_mut() {
                for block in content {
                    if let Some(fields) = block.as_object_mut() {
                        fields.remove("cache_control");
                    }
                }
            }
            let normalized = observed("measure normalized message", serde_json::to_vec(&value))?;
            metadata["normalized_hash"] = json!(self.fingerprint(b'm', &normalized));
            messages.push(metadata);
        }
        if logical_counts.iter().all(|&count| count == 0) {
            return None;
        }

        let mut context_tool = false;
        let mut fold_allowed = false;
        for tool in request.tools.iter().flatten() {
            if let ApiToolParam::Custom(tool) = tool
                && map_tool_name_from_oauth(&tool.name) == "context"
            {
                context_tool = true;
                fold_allowed = tool.input_schema["properties"]["action"]["enum"]
                    .as_array()
                    .is_some_and(|actions| actions.iter().any(|action| action == "fold"));
            }
        }
        let control = if first_attempt {
            self.control.as_ref().and_then(|request| {
                let wire = observed(
                    "measure unprojected request",
                    serde_json::to_string(request),
                )?;
                let logical = observed(
                    "measure unprojected messages",
                    serde_json::to_string(&request.messages),
                )?;
                Some((
                    wire.len(),
                    logical.len(),
                    self.counts(&wire),
                    self.counts(&logical),
                ))
            })
        } else {
            None
        };
        let attempt = Uuid::new_v4();
        self.emit(json!({
            "event": "request",
            "attempt": attempt.simple().to_string(),
            "provider": "claude-oauth-direct",
            "requested_model": model_label(&request.model),
            "thinking_disabled": matches!(request.thinking, Some(ApiThinking::Disabled)),
            "max_tokens": request.max_tokens,
            "logical_bytes": logical.len(),
            "wire_bytes": wire.len(),
            "logical_counts": logical_counts,
            "wire_counts": wire_counts,
            "context_tool": context_tool,
            "fold_allowed": fold_allowed,
            "folds": folds,
            "messages": messages,
            "control_wire_bytes": control.as_ref().map(|control| control.0),
            "control_logical_bytes": control.as_ref().map(|control| control.1),
            "control_wire_counts": control.as_ref().map(|control| &control.2),
            "control_logical_counts": control.as_ref().map(|control| &control.3),
        }))
        .then_some(attempt)
    }

    fn measure_message(
        &self,
        value: &Value,
        bytes: &[u8],
        pending_folds: &mut std::collections::HashMap<String, Value>,
        folds: &mut Vec<Value>,
        logical_counts: &mut [usize],
    ) -> Value {
        let mut counts = vec![0; self.markers.len()];
        self.count_value(value, &mut counts);
        for (total, count) in logical_counts.iter_mut().zip(&counts) {
            *total += count;
        }

        let mut tools = Vec::new();
        let mut cache = false;
        let mut signature = false;
        for block in value["content"].as_array().into_iter().flatten() {
            cache |= block.get("cache_control").is_some();
            let kind = block["type"].as_str();
            signature |= matches!(kind, Some("thinking" | "redacted_thinking"));
            let (kind, raw_id) = match kind {
                Some("tool_use") => ("call", block["id"].as_str()),
                Some("tool_result") => ("result", block["tool_use_id"].as_str()),
                _ => continue,
            };
            let Some(raw_id) = raw_id else { continue };
            let id = self.fingerprint(b't', raw_id.as_bytes());
            let mut counts = vec![0; self.markers.len()];
            let payload = if kind == "call" {
                &block["input"]
            } else {
                &block["content"]
            };
            self.count_value(payload, &mut counts);
            tools.push(json!({ "kind": kind, "id": id, "counts": counts }));

            if kind == "call"
                && block["name"]
                    .as_str()
                    .is_some_and(|name| map_tool_name_from_oauth(name) == "context")
                && payload["action"] == "fold"
                && let Some(summary) = payload["summary"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty() && s.len() <= 2400)
            {
                pending_folds.insert(
                    id,
                    json!({
                        "summary_bytes": summary.len(),
                        "summary_counts": self.counts(summary),
                    }),
                );
            } else if kind == "result"
                && block["is_error"] != true
                && let Some(mut fold) = pending_folds.remove(&id)
                && let Some(receipt) = result_text(payload).and_then(receipt_id)
            {
                fold["block_id"] = json!(receipt);
                fold["tool_id"] = json!(id);
                folds.push(fold);
            }
        }
        json!({
            "hash": self.fingerprint(b'm', bytes),
            "bytes": bytes.len(),
            "counts": counts,
            "cache": cache,
            "signature": signature,
            "tools": tools,
        })
    }

    pub(super) fn message_start(&self, attempt: Uuid, model: &str) {
        self.emit(json!({
            "event": "message_start",
            "attempt": attempt.simple().to_string(),
            "served_model": model_label(model),
        }));
    }

    pub(super) fn message_stop(&self, attempt: Uuid) {
        self.emit(json!({ "event": "message_stop", "attempt": attempt.simple().to_string() }));
    }

    fn count_value(&self, value: &Value, counts: &mut [usize]) {
        match value {
            Value::String(text) => self.count_into(text, counts),
            Value::Array(items) => items
                .iter()
                .for_each(|value| self.count_value(value, counts)),
            Value::Object(fields) => fields.iter().for_each(|(key, value)| {
                self.count_into(key, counts);
                self.count_value(value, counts);
            }),
            _ => {}
        }
    }

    fn count_into(&self, text: &str, counts: &mut [usize]) {
        for (marker, count) in self.markers.iter().zip(counts) {
            *count += text.matches(marker).count();
        }
    }

    fn counts(&self, text: &str) -> Vec<usize> {
        let mut counts = vec![0; self.markers.len()];
        self.count_into(text, &mut counts);
        counts
    }

    fn fingerprint(&self, domain: u8, bytes: &[u8]) -> String {
        let mut value = Vec::with_capacity(bytes.len() + 1);
        value.push(domain);
        value.extend_from_slice(bytes);
        Uuid::new_v5(&self.key, &value).simple().to_string()
    }

    fn emit(&self, record: Value) -> bool {
        static WRITE: Mutex<()> = Mutex::new(());
        let Ok(_guard) = WRITE.lock() else {
            return false;
        };
        let Some(mut file) = open_private(&self.home.join(OUTPUT), true) else {
            return false;
        };
        let Ok(mut line) = serde_json::to_vec(&record) else {
            return false;
        };
        line.push(b'\n');
        file.metadata().is_ok_and(|metadata| {
            metadata.len().saturating_add(line.len() as u64) <= LIMIT
                && file.write_all(&line).is_ok()
        })
    }
}

fn model_label(model: &str) -> Option<&'static str> {
    let model = strip_1m_suffix(model);
    AVAILABLE_MODELS.iter().copied().find(|&label| {
        model == label
            || model.strip_prefix(label).is_some_and(|suffix| {
                suffix.len() == 9
                    && suffix.starts_with('-')
                    && suffix.as_bytes()[1..].iter().all(u8::is_ascii_digit)
            })
    })
}

fn result_text(payload: &Value) -> Option<&str> {
    if let Some(text) = payload.as_str() {
        return Some(text);
    }
    let [block] = payload.as_array()?.as_slice() else {
        return None;
    };
    (block["type"] == "text").then(|| block["text"].as_str())?
}

fn receipt_id(text: &str) -> Option<&str> {
    let text = if let Some(timed) = text.strip_prefix("[tool timing: ") {
        let (timing, rest) = timed.split_once(']')?;
        if timing.len() > 256 || timing.contains(['\n', '\r']) {
            return None;
        }
        rest.strip_prefix([' ', '\n'])?
    } else {
        text
    };
    let (id, numbers) = text
        .strip_prefix("Context fold ")?
        .strip_suffix(". Applies at a safe rebuild after this tool group closes.")?
        .split_once(" deferred. Estimated tokens before ")?;
    let hash = id.strip_prefix("fold:")?;
    if hash.len() != 32
        || !hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let (before, after) = numbers.split_once(" after ")?;
    if before.parse::<usize>().is_err() || after.parse::<usize>().is_err() {
        return None;
    }
    Some(id)
}

#[cfg(unix)]
fn isolated_home(home: &Path) -> Option<PathBuf> {
    let root = observed(
        "resolve temporary directory",
        Path::new("/tmp").canonicalize(),
    )?;
    let parent = observed("resolve observer parent", home.parent()?.canonicalize())?;
    let name = home.file_name()?.to_str()?;
    let suffix = name.strip_prefix("jcode-native-proof-")?;
    if parent != root || suffix.len() < 6 || !suffix.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let candidate = parent.join(name);
    let metadata = observed("inspect observer home", candidate.symlink_metadata())?;
    (metadata.is_dir() && metadata.mode() & 0o777 == 0o700).then_some(candidate)
}

#[cfg(not(unix))]
fn isolated_home(_: &Path) -> Option<PathBuf> {
    None
}

#[cfg(unix)]
fn open_private(path: &Path, append: bool) -> Option<File> {
    let mut options = OpenOptions::new();
    let before = match path.symlink_metadata() {
        Ok(metadata)
            if metadata.is_file() && metadata.mode() & 0o777 == 0o600 && metadata.nlink() == 1 =>
        {
            Some(metadata)
        }
        Err(error) if append && error.kind() == std::io::ErrorKind::NotFound => {
            options.create_new(true).mode(0o600);
            None
        }
        _ => return None,
    };
    let file = observed(
        "open observer file",
        options.read(!append).append(append).open(path),
    )?;
    let after = observed("inspect observer file", file.metadata())?;
    before
        .as_ref()
        .is_none_or(|metadata| metadata.ino() == after.ino() && metadata.dev() == after.dev())
        .then_some(file)
}

#[cfg(not(unix))]
fn open_private(_: &Path, _: bool) -> Option<File> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use jcode_provider_core::request_compression;

    #[test]
    fn receipt_requires_a_single_complete_tool_result() {
        let id = "fold:0123456789abcdef0123456789abcdef";
        let text = format!(
            "[tool timing: duration=1ms]\nContext fold {id} deferred. Estimated tokens before 51 after 3. Applies at a safe rebuild after this tool group closes."
        );
        let block = json!({"type":"text","text":text});
        assert_eq!(result_text(&json!([block])).and_then(receipt_id), Some(id));
        assert_eq!(receipt_id(&text.replace("]\n", "] ")), Some(id));
        assert!(result_text(&json!([block, block])).is_none());
        assert!(receipt_id(&format!("quoted\n{text}")).is_none());
    }

    #[test]
    fn observes_attached_body_and_paired_fold_without_recording_payloads() {
        let directory = tempfile::tempdir().unwrap();
        let marker = "JCODE_PROOF_TEST_SOURCE_X1";
        let protected = "JCODE_PROOF_TEST_LATE_X2";
        let fold = "fold:0123456789abcdef0123456789abcdef";
        let summary = "private synthetic summary";
        let proof = Proof {
            home: directory.path().to_owned(),
            key: Uuid::new_v4(),
            markers: vec![marker.to_owned(), protected.to_owned()],
            control: None,
        };
        let request = ApiRequest {
            model: "claude-sonnet-5-6".into(),
            max_tokens: 1024,
            system: None,
            messages: vec![
                ApiMessage {
                    role: "assistant".into(),
                    content: vec![ApiContentBlock::ToolUse {
                        id: "never-log-this-tool-id".into(),
                        name: "context".into(),
                        input: json!({"action":"fold","summary":summary}),
                        cache_control: None,
                    }],
                },
                ApiMessage {
                    role: "user".into(),
                    content: vec![
                        ApiContentBlock::ToolResult {
                            tool_use_id: "never-log-this-tool-id".into(),
                            content: ToolResultContent::Text(format!(
                                "Context fold {fold} deferred. Estimated tokens before 2000 after 700. Applies at a safe rebuild after this tool group closes."
                            )),
                            is_error: false,
                            cache_control: None,
                        },
                        ApiContentBlock::Text {
                            text: format!(r#"{marker} {{"copy":"{marker}"}} {protected}"#),
                            cache_control: None,
                        },
                    ],
                },
            ],
            tools: None,
            tool_choice: None,
            metadata: None,
            thinking: None,
            output_config: None,
            temperature: None,
            service_tier: None,
            speed: None,
            stream: true,
            effort_record: None,
        };
        let builder = request_compression::json_body(
            Client::new().post(API_URL_OAUTH),
            API_URL_OAUTH,
            &request,
            CompressionMode::Off,
        )
        .unwrap();
        let http = builder.try_clone().unwrap().build().unwrap();
        let bytes = http.body().unwrap().as_bytes().unwrap();
        let attempt = proof.request(&builder, &request, true).unwrap();
        proof.message_start(attempt, "claude-haiku-5-5");
        proof.message_stop(attempt);

        let raw = std::fs::read_to_string(directory.path().join(OUTPUT)).unwrap();
        for forbidden in [marker, protected, summary, "never-log-this-tool-id"] {
            assert!(!raw.contains(forbidden));
        }
        let records: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 3);
        let observed = &records[0];
        assert_eq!(observed["wire_bytes"], bytes.len());
        assert_eq!(observed["wire_counts"], json!([2, 1]));
        assert_eq!(observed["logical_counts"], json!([2, 1]));
        assert_eq!(observed["folds"][0]["block_id"], fold);
        assert_eq!(observed["folds"][0]["summary_bytes"], summary.len());
        assert_eq!(
            observed["messages"][0]["tools"][0]["id"],
            observed["messages"][1]["tools"][0]["id"]
        );
        assert_eq!(observed["control_wire_bytes"], Value::Null);
        assert_eq!(records[1]["served_model"], "claude-haiku-5-5");
        assert_eq!(records[1]["attempt"], observed["attempt"]);
        assert_eq!(records[2]["event"], "message_stop");
    }

    #[test]
    fn private_files_reject_links_and_public_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        let link = directory.path().join(OUTPUT);
        std::fs::write(&target, b"intact").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, &link).unwrap();
        assert!(open_private(&link, true).is_none());
        std::fs::remove_file(&link).unwrap();
        std::fs::hard_link(&target, &link).unwrap();
        assert!(open_private(&link, true).is_none());
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(open_private(&target, false).is_none());
    }
}
