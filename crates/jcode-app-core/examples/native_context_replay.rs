//! Offline replay of the persistent history portion of logical requests.
//!
//! Run with a private disposable JCODE_HOME and pass one manifest row per line
//! on stdin. Set JCODE_HOOKS_DISABLED=1. Fingerprints are optional via
//! NATIVE_CONTEXT_REPLAY_FINGERPRINTS.
#[path = "native_context_replay/arm.rs"]
mod arm;
#[path = "native_context_replay/artifacts.rs"]
mod artifacts;
#[path = "native_context_replay/dispatch.rs"]
mod dispatch;
#[path = "native_context_replay/relevance.rs"]
mod relevance;

use jcode_base::compaction::{CompactionManager, CompactionReplayFormat, message_token_estimate};
use jcode_base::session::{Session, StoredMessage, StoredReplayEventKind};
use jcode_message_types::{ContentBlock, Message, Role};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Deserialize, Serialize)]
struct Sample {
    alias: String,
    tree: String,
    role: String,
    profile: String,
    #[serde(skip_serializing)]
    file: PathBuf,
    family: String,
    split: String,
}

#[derive(Default, Serialize)]
struct Metrics {
    #[serde(flatten)]
    dispatch: dispatch::Counters,
    mode: &'static str,
    route: &'static str,
    fold_gate: &'static str,
    runtime_provider: &'static str,
    profile_reader: bool,
    profile_navigation: bool,
    hints: usize,
    hint_bytes: usize,
    fold_denied: usize,
    no_candidate: usize,
    fold_rejected_control: usize,
    artifact_bytes: u64,
    artifact_files: usize,
    fold_offers: usize,
    fold_probes: usize,
    fold_rejections: usize,
    folds: usize,
    forced_calls: usize,
    forced_request_bytes: usize,
    forced_request_tokens: usize,
    projected_requests: usize,
    forced_before_tokens: usize,
    forced_after_tokens: usize,
    forced_suffix_tokens: usize,
    fold_ns: u128,
    #[serde(skip)]
    pending_cold_boundary: bool,
    model_family: String,
    requests: usize,
    inherited_responses: usize,
    cold_prefix_bytes: usize,
    peak_bytes: usize,
    warm_delta_bytes: usize,
    config_sha256: String,
    token_budget: usize,
    history_bytes: usize,
    history_tokens: usize,
    tool_results: usize,
    tool_bytes: usize,
    peak_tokens: usize,
    common_prefix_bytes: usize,
    active_messages: usize,
    peak_active_messages: usize,
    source_messages: usize,
    source_tool_results: usize,
    verified_originals: usize,
    verified_original_bytes: usize,
    missing_originals: usize,
    unknown_originals: usize,
    omitted_responses: usize,
    unconfirmed_tail: bool,
    compaction_events: usize,
    checkpoint_requests: usize,
    uncertain_history_requests: usize,
    tool_bytes_after_history_loss: usize,
    partial: bool,
    errors: usize,
    issues: Vec<&'static str>,
    load_ns: u128,
    replay_ns: u128,
    prepare_ns: u128,
    measure_ns: u128,
    original_read_ns: u128,
    elapsed_ns: u128,
}

impl Metrics {
    fn loss(&mut self, code: &'static str) {
        self.partial = true;
        if !self.issues.contains(&code) {
            self.issues.push(code);
        }
    }

    fn fail(&mut self, code: &'static str) {
        self.errors += 1;
        self.loss(code);
    }
}

#[derive(Serialize)]
struct Report<'a> {
    schema: u8,
    scope: &'static str,
    #[serde(flatten)]
    sample: &'a Sample,
    #[serde(flatten)]
    metrics: Metrics,
}

#[derive(Serialize)]
struct Fingerprint<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    intent_sha256: Option<String>,
    alias: &'a str,
    request: usize,
    source_prefix_messages: usize,
    history_bytes: usize,
    history_tokens: usize,
    common_prefix_bytes: usize,
    history_uncertain: bool,
    inferred_envelope: bool,
    projected: bool,
    forced_calls: usize,
    model_family: &'a str,
    active_messages: usize,
    tool_results: usize,
    tool_bytes: usize,
    prepare_ns: u128,
    sha256: String,
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    std::panic::set_hook(Box::new(|_| {
        eprintln!("native context replay failed unexpectedly")
    }));
    if let Err(code) = run().await {
        eprintln!("native context replay: {code}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), &'static str> {
    if jcode_env::var("JCODE_HOOKS_DISABLED").as_deref() != Ok("1") {
        return Err("tool replay requires JCODE_HOOKS_DISABLED=1");
    }
    let home = private_home().ok_or("expected a private disposable JCODE_HOME")?;
    if !matches!(
        fs::symlink_metadata(home.join("todos")),
        Err(error) if error.kind() == io::ErrorKind::NotFound
    ) {
        return Err("disposable replay home contains a todo directory");
    }
    let mut fingerprints = open_evidence("NATIVE_CONTEXT_REPLAY_FINGERPRINTS")?;
    let schema = match jcode_env::var_os("NATIVE_CONTEXT_REPLAY_VERSION").as_deref() {
        None => 8,
        Some(value) if value == "8" => 8,
        Some(value) if value == "9" => 9,
        _ => return Err("unsupported replay version"),
    };
    let mut selections = if schema == 9 {
        let Some(file) = open_evidence("NATIVE_CONTEXT_REPLAY_SELECTIONS")? else {
            return Err("missing selection evidence path");
        };
        Some(file)
    } else {
        None
    };
    let mut output = BufWriter::new(io::stdout().lock());
    for line in io::stdin().lock().lines() {
        let line = line.map_err(|_| "cannot read manifest")?;
        let sample: Sample = serde_json::from_str(&line).map_err(|_| "invalid manifest row")?;
        if !sample.valid_labels() {
            return Err("invalid manifest labels");
        }
        let started = Instant::now();
        let mut metrics = Metrics::default();
        metrics.dispatch.selection = (schema == 9).then(relevance::Selection::default);
        match load(&home.join("staged"), &sample.file, &mut metrics) {
            Some(source) => {
                let replay_started = Instant::now();
                replay(
                    &source,
                    &home,
                    &sample.alias,
                    &mut metrics,
                    &mut fingerprints,
                )
                .await
                .map_err(|_| "cannot write replay fingerprint")?;
                metrics.replay_ns = replay_started.elapsed().as_nanos();
            }
            None => metrics.fail("snapshot_unavailable"),
        }
        metrics.dispatch.finish();
        if let (Some(writer), Some(selection)) = (&mut selections, &mut metrics.dispatch.selection)
        {
            for mut record in selection.records.drain(..) {
                record["alias"] = serde_json::Value::String(sample.alias.clone());
                write_row(writer, &record).map_err(|_| "cannot write selection evidence")?;
            }
        }
        metrics.elapsed_ns = started.elapsed().as_nanos();
        write_row(
            &mut output,
            &Report {
                schema,
                scope: "logical_history_at_saved_response_boundaries",
                sample: &sample,
                metrics,
            },
        )
        .map_err(|_| "cannot write report")?;
        output.flush().map_err(|_| "cannot flush report")?;
    }
    if let Some(writer) = &mut selections {
        writer.flush().map_err(|_| "cannot flush selections")?;
    }
    if let Some(writer) = &mut fingerprints {
        writer.flush().map_err(|_| "cannot flush fingerprints")?;
    }
    Ok(())
}

impl Sample {
    fn valid_labels(&self) -> bool {
        fn valid_label(label: &str) -> bool {
            !label.is_empty()
                && label.len() <= 128
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        }
        [&self.alias, &self.tree, &self.profile, &self.family]
            .into_iter()
            .all(|label| valid_label(label))
            && matches!(self.role.as_str(), "main" | "worker")
            && matches!(self.split.as_str(), "dev" | "holdout")
    }
}

fn private_home() -> Option<PathBuf> {
    let configured = PathBuf::from(jcode_env::var_os("JCODE_HOME")?);
    let Ok(home) = configured.canonicalize() else {
        return None;
    };
    if !configured.is_absolute()
        || !private_directory(&home)
        || !jcode_base::storage::running_with_sandboxed_home()
    {
        return None;
    }
    Some(home)
}

#[cfg(unix)]
fn private_directory(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_dir() && m.permissions().mode() & 0o077 == 0)
}

#[cfg(not(unix))]
fn private_directory(_path: &Path) -> bool {
    false
}

fn open_evidence(key: &str) -> Result<Option<BufWriter<File>>, &'static str> {
    let Some(path) = jcode_env::var_os(key).map(PathBuf::from) else {
        return Ok(None);
    };
    if !path.is_absolute() || !path.parent().is_some_and(private_directory) {
        return Err("expected an absolute fingerprint path in a private directory");
    }
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .write(true)
        .create_new(true)
        .open(path)
        .map(BufWriter::new)
        .map(Some)
        .map_err(|_| "cannot create fingerprint file")
}

fn optional_regular_file(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(metadata) => metadata.is_file(),
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    }
}

fn load(home: &Path, path: &Path, metrics: &mut Metrics) -> Option<Session> {
    let sessions = home.join("sessions");
    if !path.is_absolute()
        || path.extension().is_none_or(|ext| ext != "json")
        || !path
            .parent()?
            .canonicalize()
            .is_ok_and(|dir| dir == sessions)
        || !sessions.canonicalize().is_ok_and(|dir| dir == sessions)
    {
        return None;
    }
    let snapshot = sessions.join(path.file_name()?);
    let journal = jcode_base::session::session_journal_path_from_snapshot(&snapshot);
    let journal_backup = journal.with_extension("corrupt.jsonl");
    let snapshot_backup = snapshot.with_extension("bak");
    if [&snapshot, &journal, &journal_backup, &snapshot_backup]
        .into_iter()
        .any(|entry| !optional_regular_file(entry))
    {
        return None;
    }

    let started = Instant::now();
    let loaded = match Session::load_from_path(&snapshot) {
        Ok(session) => Some(session),
        Err(_) => {
            metrics.loss("session_load_error");
            None
        }
    }
    .filter(|s| {
        snapshot.file_stem().and_then(|v| v.to_str()) == Some(s.id())
            && s.id().starts_with("session_")
            && s.id()
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    });
    metrics.load_ns = started.elapsed().as_nanos();
    if journal_backup.is_file() {
        metrics.loss("journal_corruption");
    }
    if snapshot_backup.is_file() {
        metrics.loss("snapshot_backup_present");
    }
    loaded
}

// The stored provider key describes a credential family (and may contain
// an account label). The live Agent selects replay by execution provider.
// Resolve the fixed experimental route once and never export a raw key.
fn runtime_provider(session_key: Option<&str>) -> Option<&'static str> {
    use jcode_provider_core::{AuthRoute, parse_provider_hint, provider_key};
    let key = session_key?.split(':').next()?;
    if let Some(auth) = AuthRoute::parse(key) {
        return Some(provider_key(auth.active_provider()));
    }
    match key {
        "opencode-go" | "openai-compatible" => Some("openrouter"),
        _ => parse_provider_hint(key).map(provider_key),
    }
}

fn profile_access(source: &Session) -> (bool, bool) {
    let mut allowed = None;
    let mut disabled = std::collections::HashSet::new();
    let grant = source.spawn_grant();
    if let Some(grant) = grant {
        allowed = grant
            .tools
            .as_ref()
            .map(|names| names.iter().cloned().collect());
        disabled.extend(grant.exclude_tools.iter().cloned());
    }
    if let Some(name) = source
        .agent_profile()
        .or_else(|| grant.and_then(|g| g.profile.as_deref()))
        && name != "default"
    {
        // No user-supplied profile code or instructions files in a replay.
        let Ok(profile) = jcode_base::agent_profile::resolve_profile(name, &Default::default())
        else {
            return (false, false);
        };
        profile.narrow_selection(&mut allowed, &mut disabled);
    }
    let permits = |name: &str| {
        !disabled.contains(name) && allowed.as_ref().is_none_or(|names| names.contains(name))
    };
    let reader = permits("read_result");
    (
        reader,
        reader && permits("context") && permits("conversation_search"),
    )
}

async fn replay(
    source: &Session,
    home: &Path,
    alias: &str,
    metrics: &mut Metrics,
    fingerprints: &mut Option<impl Write>,
) -> io::Result<()> {
    // Image markers include the original session identity. Keep it in
    // this private process. Staged inputs live below home/staged, outside
    // the ordinary sessions and artifact directories used by the arm.
    let mut prefix = Session::create_with_id(
        source.id().to_owned(),
        source.parent_id().map(str::to_owned),
        None,
    );
    if source.is_swarm_worker() {
        prefix.mark_swarm_worker();
    }
    // Agent tool dispatch clones the Registry and gets a fresh guard manager.
    // History accumulation belongs to the request projection manager.
    let provider = runtime_provider(source.provider_key());
    metrics.runtime_provider = provider.unwrap_or("unknown");
    (metrics.profile_reader, metrics.profile_navigation) = profile_access(source);
    let mut dispatch = dispatch::Dispatch::new(provider, source.model()).await;
    let mut manager = CompactionManager::new();
    manager.set_active_model(provider, source.model());
    metrics.token_budget = manager.token_budget();
    metrics.model_family = format!("{:?}", manager.token_family());
    metrics.config_sha256 = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(manager.effective_config())?)
    );
    let format =
        CompactionReplayFormat::for_route(provider.unwrap_or(""), source.model().unwrap_or(""));
    if provider.is_none() || source.model().is_none() {
        metrics.loss("unknown_route");
    }

    metrics.route = match format {
        CompactionReplayFormat::OpenAiResponses => "openai_responses",
        CompactionReplayFormat::PlainText => "plain_text",
        CompactionReplayFormat::AppendOnlyText => "append_only_text",
    };
    dispatch.session = prefix.id().to_owned();
    arm::setup(&mut dispatch.registry, &manager, source, format, metrics).await;
    let mut uncertain_prefix = metrics.partial;
    let events = source.replay_events();
    metrics.compaction_events = events
        .iter()
        .filter(|event| matches!(event.kind, StoredReplayEventKind::Compaction { .. }))
        .count();
    let first_compaction = events
        .iter()
        .filter(|event| matches!(event.kind, StoredReplayEventKind::Compaction { .. }))
        .map(|event| event.timestamp)
        .min();
    // Divider summaries have no authoritative provider checkpoint payload or
    // request join. Keep the surviving transcript and flag affected requests.
    let historical_checkpoint = source.compaction().is_some();
    if historical_checkpoint || first_compaction.is_some() {
        metrics.loss("checkpoint_timeline_unavailable");
    }

    let mut previous = Vec::new();
    let mut current = Vec::new();
    for row in source.iter_messages() {
        let checkpoint_uncertain = match (first_compaction, row.timestamp) {
            (Some(compacted_at), Some(at)) => compacted_at <= at,
            (Some(_), None) => true,
            (None, _) => historical_checkpoint,
        };
        let inherited = row.timestamp.is_some_and(|at| at < source.created_at());
        if matches!(row.role, Role::Assistant) && inherited {
            metrics.inherited_responses += 1;
        }
        if matches!(row.role, Role::Assistant) && !inherited {
            emit_boundary(
                &mut prefix,
                &mut manager,
                format,
                alias,
                metrics,
                fingerprints,
                &mut previous,
                &mut current,
                uncertain_prefix || checkpoint_uncertain,
            )?;
        }
        if let Some(selection) = &mut metrics.dispatch.selection {
            selection.capture(&prefix, row);
        }
        let row = dispatch
            .replay_row(
                row,
                home,
                source.id(),
                inherited,
                metrics,
                &mut uncertain_prefix,
            )
            .await;
        if metrics.unknown_originals > 0
            || metrics.missing_originals > 0
            || metrics.dispatch.tool_matches_missing > 0
            || metrics.dispatch.tool_gate_errors > 0
            || metrics.dispatch.tool_handles != metrics.dispatch.verified_generated_files
        {
            uncertain_prefix = true;
        }
        if metrics.mode == "off" && metrics.dispatch.tool_output_mismatches > 0 {
            metrics.loss("stock_guard_changed_saved_result");
            uncertain_prefix = true;
        }
        manager.notify_message_added_blocks(&row.content);
        prefix.append_stored_message(row.clone());
        metrics.source_messages += 1;

        if !inherited && source.has_omitted_response_after(&row.id) {
            metrics.omitted_responses += 1;
            emit_boundary(
                &mut prefix,
                &mut manager,
                format,
                alias,
                metrics,
                fingerprints,
                &mut previous,
                &mut current,
                uncertain_prefix || checkpoint_uncertain,
            )?;
        }
    }

    let artifacts = home.join("session-tool-results").join(prefix.id());
    if artifacts.try_exists()? {
        for item in fs::read_dir(artifacts)? {
            let item = item?;
            if !item.file_type()?.is_file() {
                return Err(io::Error::other("unexpected artifact type"));
            }
            metrics.artifact_files += 1;
            metrics.artifact_bytes += item.metadata()?.len();
        }
    }
    metrics.unconfirmed_tail = source.last_message().is_some_and(|row| {
        matches!(row.role, Role::User) && !source.has_omitted_response_after(&row.id)
    });
    if metrics.unconfirmed_tail {
        metrics.loss("unconfirmed_tail");
    }
    if metrics.requests == 0 {
        metrics.loss("no_observed_response_boundary");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_boundary(
    prefix: &mut Session,
    manager: &mut CompactionManager,
    format: CompactionReplayFormat,
    alias: &str,
    metrics: &mut Metrics,
    fingerprints: &mut Option<impl Write>,
    previous: &mut Vec<u8>,
    current: &mut Vec<u8>,
    uncertain: bool,
) -> io::Result<()> {
    let started = Instant::now();
    let projected = arm::boundary(prefix, manager, format, metrics)?;
    let messages = project_request(prefix, manager, format);
    if projected {
        metrics.projected_requests += 1;
    }
    let prepare_ns = started.elapsed().as_nanos();
    metrics.prepare_ns += prepare_ns;
    let started = Instant::now();
    current.clear();
    serialize_history(current, &messages)?;
    let common = common_prefix(current, previous);
    let tokens = messages
        .iter()
        .map(|m| message_token_estimate(manager.token_family(), m))
        .sum::<usize>();
    let mut tool_bytes = 0;
    let mut tool_results = 0;
    for block in messages.iter().flat_map(|m| m.content.iter()) {
        if let ContentBlock::ToolResult { content, .. } = block {
            tool_results += 1;
            tool_bytes += content.len();
        }
    }
    metrics.requests += 1;
    metrics.history_bytes += current.len();
    metrics.peak_bytes = metrics.peak_bytes.max(current.len());
    if metrics.requests == 1 {
        metrics.cold_prefix_bytes = current.len();
    }
    metrics.warm_delta_bytes += current.len() - common;
    metrics.history_tokens += tokens;
    metrics.peak_tokens = metrics.peak_tokens.max(tokens);
    metrics.common_prefix_bytes += common;
    metrics.tool_results += tool_results;
    metrics.tool_bytes += tool_bytes;
    metrics.active_messages += messages.len();
    metrics.peak_active_messages = metrics.peak_active_messages.max(messages.len());
    metrics.checkpoint_requests += usize::from(manager.compacted_count() > 0);
    if uncertain {
        metrics.uncertain_history_requests += 1;
        metrics.tool_bytes_after_history_loss += tool_bytes;
    }
    if let Some(writer) = fingerprints {
        write_row(
            writer,
            &Fingerprint {
                intent_sha256: metrics
                    .dispatch
                    .selection
                    .as_ref()
                    .map(relevance::Selection::fingerprint),
                alias,
                request: metrics.requests,
                source_prefix_messages: metrics.source_messages,
                history_bytes: current.len(),
                history_tokens: tokens,
                common_prefix_bytes: common,
                history_uncertain: uncertain,
                inferred_envelope: metrics.dispatch.metadata_unavailable > 0,
                projected,
                forced_calls: metrics.forced_calls,
                model_family: &metrics.model_family,
                active_messages: messages.len(),
                tool_results,
                tool_bytes,
                prepare_ns,
                sha256: format!("{:x}", Sha256::digest(&*current)),
            },
        )?;
    }
    std::mem::swap(previous, current);
    metrics.measure_ns += started.elapsed().as_nanos();
    Ok(())
}

// Match byte-for-byte while letting equal runs use slice comparison.
fn common_prefix(current: &[u8], previous: &[u8]) -> usize {
    let len = current.len().min(previous.len());
    let mut matched = 0;
    for (left, right) in current[..len]
        .chunks(8192)
        .zip(previous[..len].chunks(8192))
    {
        if left == right {
            matched += left.len();
        } else {
            return matched + left.iter().zip(right).take_while(|(a, b)| a == b).count();
        }
    }
    matched
}

fn project_request(
    prefix: &mut Session,
    manager: &mut CompactionManager,
    format: CompactionReplayFormat,
) -> Vec<Message> {
    manager
        .messages_for_api_session(prefix, true, format)
        .messages
}

#[derive(Serialize)]
struct LogicalMessage<'a> {
    role: &'a Role,
    content: Vec<&'a ContentBlock>,
}

fn serialize_history(output: &mut Vec<u8>, messages: &[Message]) -> io::Result<()> {
    use serde::ser::SerializeSeq;
    let mut serializer = serde_json::Serializer::new(output);
    let mut list = serde::Serializer::serialize_seq(&mut serializer, Some(messages.len()))?;
    for message in messages {
        let content = message
            .content
            .iter()
            .filter(|block| !matches!(block, ContentBlock::ReasoningTrace { .. }))
            .collect();
        list.serialize_element(&LogicalMessage {
            role: &message.role,
            content,
        })?;
    }
    Ok(list.end()?)
}

fn write_row(output: &mut impl Write, row: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *output, row)?;
    output.write_all(b"\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: text.into(),
            cache_control: None,
        }]
    }

    #[test]
    fn replay_selects_provider_protocol_without_forwarding_account_labels() {
        for key in ["openai-oauth", "openai-api-key", "openai-oauth:demo"] {
            let provider = runtime_provider(Some(key)).unwrap();
            assert_eq!(provider, "openai");
            assert_eq!(
                CompactionReplayFormat::for_route(provider, "gpt-6.2-sol"),
                CompactionReplayFormat::OpenAiResponses
            );
        }
        assert_eq!(runtime_provider(Some("claude-oauth:demo")), Some("claude"));
        assert_eq!(
            runtime_provider(Some("openai-compatible:demo")),
            Some("openrouter")
        );
        assert_eq!(runtime_provider(Some("private-slot")), None);
        assert_eq!(runtime_provider(None), None);
    }

    #[tokio::test]
    async fn replay_reads_only_the_prefix_before_the_response() {
        let home = tempfile::tempdir().unwrap();
        let mut source = Session::create_with_id("session-example".into(), None, None);
        source.set_system_prompt(Some("final prompt".into()));
        source.add_message(Role::User, text("query"));
        source.add_message(Role::Assistant, text("answer"));
        source.add_message(Role::User, text("later query"));
        source.add_message(Role::Assistant, text("later answer"));
        source.add_message(Role::User, text("unconfirmed"));

        let mut fingerprints = Some(Vec::new());
        let mut metrics = Metrics::default();
        replay(
            &source,
            home.path(),
            "alias",
            &mut metrics,
            &mut fingerprints,
        )
        .await
        .unwrap();
        let rows = fingerprints.unwrap();
        let rows = std::str::from_utf8(&rows)
            .unwrap()
            .lines()
            .map(|row| serde_json::from_str::<serde_json::Value>(row).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(metrics.requests, 2);
        assert!(metrics.unconfirmed_tail);
        let first = br#"[{"role":"user","content":[{"type":"text","text":"query"}]}]"#;
        assert_eq!(rows[0]["sha256"], format!("{:x}", Sha256::digest(first)));
        assert_eq!(rows[0]["source_prefix_messages"], 1);
        assert_eq!(rows[1]["source_prefix_messages"], 3);
        assert_eq!(rows[1]["common_prefix_bytes"], first.len() - 1);
    }

    #[tokio::test]
    async fn inherited_responses_supply_context_without_charging_another_call() {
        let home = tempfile::tempdir().unwrap();
        let mut parent = Session::create(None, None);
        parent.add_message(Role::User, text("before fork"));
        parent.add_message(Role::Assistant, text("inherited"));
        let mut fork = Session::create(Some(parent.id().to_owned()), None);
        for msg in parent.iter_messages() {
            let mut msg = msg.clone();
            msg.timestamp = Some(fork.created_at() - chrono::Duration::seconds(1));
            fork.append_stored_message(msg);
        }
        fork.add_message(Role::User, text("after fork"));
        fork.add_message(Role::Assistant, text("child reply"));
        let mut metrics = Metrics::default();
        let mut fingerprints = Some(Vec::new());
        replay(&fork, home.path(), "alias", &mut metrics, &mut fingerprints)
            .await
            .unwrap();
        assert_eq!(metrics.requests, 1);
        assert_eq!(metrics.inherited_responses, 1);
        assert_eq!(metrics.active_messages, 3);
    }

    #[tokio::test]
    async fn image_markers_keep_their_session_identity() {
        let home = tempfile::tempdir().unwrap();
        let mut source = Session::create_with_id("session-with-images".into(), None, None);
        source.add_message(
            Role::User,
            vec![ContentBlock::Image {
                media_type: "image/png".into(),
                data: "YWJj".into(),
            }],
        );
        let mut expected = Vec::new();
        serialize_history(&mut expected, source.provider_messages()).unwrap();
        source.add_message(Role::Assistant, text("synthetic answer"));

        let mut metrics = Metrics::default();
        let mut fingerprints = Some(Vec::new());
        replay(
            &source,
            home.path(),
            "alias",
            &mut metrics,
            &mut fingerprints,
        )
        .await
        .unwrap();
        let row: serde_json::Value = serde_json::from_slice(&fingerprints.unwrap()).unwrap();
        assert_eq!(row["sha256"], format!("{:x}", Sha256::digest(expected)));
    }

    #[tokio::test]
    async fn long_history_does_not_reduce_the_top_level_tool_guard() {
        let sandbox = jcode_base::auth::test_sandbox::AuthTestSandbox::new().unwrap();
        let home = sandbox.root().canonicalize().unwrap();
        let mut source = Session::create_with_id("session-long-history".into(), None, None);
        let preceding = "4 ".repeat(CompactionManager::new().token_budget() * 2);
        source.add_message(Role::User, text(&preceding));
        source.add_message(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "call-after-long-history".into(),
                name: "read".into(),
                input: serde_json::json!({}),
                thought_signature: None,
            }],
        );
        let output = "x".repeat(16 * 1024);
        source.add_message(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_use_id: "call-after-long-history".into(),
                content: output.clone(),
                is_error: None,
            }],
        );
        source.add_message(Role::Assistant, text("received the result"));

        let mut metrics = Metrics::default();
        replay(&source, &home, "alias", &mut metrics, &mut None::<Vec<u8>>)
            .await
            .unwrap();
        assert!(metrics.peak_tokens > metrics.token_budget);
        assert_eq!(metrics.dispatch.tool_runs, 1);
        assert_eq!(metrics.dispatch.tool_guarded_bytes, output.len());
        assert_eq!(metrics.dispatch.tool_handles, 0);
    }

    #[tokio::test]
    async fn final_checkpoint_is_never_replayed_into_the_first_request() {
        let home = tempfile::tempdir().unwrap();
        let mut source = Session::create_with_id("session-example".into(), None, None);
        source.add_message(Role::User, text("keep this query"));
        source.add_message(Role::Assistant, text("answer for the query"));
        source.adopt_compaction(Some(jcode_base::session::StoredCompactionState {
            summary_text: "unrelated future checkpoint".into(),
            plan_context: Some("later plan".into()),
            openai_encrypted_content: None,
            snapcompact: None,
            covers_up_to_turn: 2,
            original_turn_count: 2,
            compacted_count: 2,
        }));
        let mut metrics = Metrics::default();
        let mut fingerprints = Some(Vec::new());
        replay(
            &source,
            home.path(),
            "alias",
            &mut metrics,
            &mut fingerprints,
        )
        .await
        .unwrap();
        let row: serde_json::Value = serde_json::from_slice(&fingerprints.unwrap()).unwrap();
        let expected = br#"[{"role":"user","content":[{"type":"text","text":"keep this query"}]}]"#;
        assert_eq!(row["sha256"], format!("{:x}", Sha256::digest(expected)));
        assert_eq!(metrics.uncertain_history_requests, 1);
    }
}
