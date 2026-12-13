use crate::BridgeConfig;
use crate::state::{TaskRecord, TaskStore, now_unix_ms, sha256_hex};
use crate::transport::ClientConnector;
use anyhow::{Context, Result, bail};
use jcode_harness_api::{
    ApiEvent, ApiRequest, AskAnswer, AskResponse, HistoryMessage, QueuedPrompt, QueuedPromptMode,
    RoutingGateChoice, ToolConfiguration, TurnStopReason,
};
use jcode_sdk::{CreateSessionOptions, EventStream, JcodeClient, RuntimeInfo};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

const ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);
const HYDRATION_GRACE: Duration = Duration::from_millis(150);
const MAX_WAIT_SECS: f64 = 300.0;

pub struct ToolEngine {
    pub config: BridgeConfig,
    pub store: TaskStore,
    pub connector: Arc<dyn ClientConnector>,
}

impl ToolEngine {
    pub fn new(config: BridgeConfig, connector: Arc<dyn ClientConnector>) -> Self {
        let store = TaskStore::new(config.state_file.clone());
        Self {
            config,
            store,
            connector,
        }
    }

    pub fn call_tool(&self, name: &str, args: Value) -> Result<Value> {
        let args = if args.is_null() { json!({}) } else { args };
        match name {
            "jcode_list_sessions" => self.list_sessions(serde_json::from_value(args)?),
            "jcode_list_models" => self.list_models(serde_json::from_value(args)?),
            "jcode_submit_task" => self.submit_task(serde_json::from_value(args)?),
            "jcode_get_task" => self.get_task(serde_json::from_value(args)?),
            "jcode_control_task" => self.control_task(serde_json::from_value(args)?),
            "jcode_respond" => self.respond(serde_json::from_value(args)?),
            other => bail!("unknown tool: {other}"),
        }
    }

    fn list_sessions(&self, args: ListSessionsArgs) -> Result<Value> {
        let client = self.connector.connect()?;
        let frame = client
            .request(ApiRequest::ListSessions {
                include_archived: args.include_archived.unwrap_or(false),
                limit: args.limit,
            })
            .context("ListSessions failed")?;
        let sessions = match frame.event {
            ApiEvent::Sessions { sessions, .. } => sessions,
            ApiEvent::Error { code, message } => bail!("jcode error ({code:?}): {message}"),
            other => bail!("unexpected reply to list_sessions: {other:?}"),
        };
        let items: Vec<Value> = sessions
            .into_iter()
            .map(|s| {
                json!({
                    "session_id": s.session_id,
                    "title": s.title,
                    "working_dir": s.working_dir,
                    "status": s.status,
                    "archived": s.archived,
                    "updated_at_ms": s.updated_at_ms,
                    "last_active_at_ms": s.last_active_at_ms,
                    "transcript_bytes": s.transcript_bytes,
                })
            })
            .collect();
        Ok(json!({
            "count": items.len(),
            "sessions": items,
        }))
    }

    fn list_models(&self, args: ListModelsArgs) -> Result<Value> {
        let client = self.connector.connect()?;
        if let Some(sid) = args
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            client
                .attach_session(sid)
                .with_context(|| format!("failed to attach session '{sid}'"))?;
            match client.get_runtime_info(sid) {
                Ok(info) => {
                    return Ok(json!({
                        "session_id": info.session_id,
                        "current_model": info.model,
                        "provider": info.provider,
                        "reasoning_effort": info.reasoning_effort,
                        "auth_method": info.auth_method,
                        "account_label": info.account_label,
                        "routes": info.routes,
                    }));
                }
                Err(_) => {
                    let (models, current) = client
                        .list_models(sid)
                        .with_context(|| format!("failed to list models for '{sid}'"))?;
                    return Ok(json!({
                        "session_id": sid,
                        "current_model": current,
                        "models": models,
                    }));
                }
            }
        }

        let (current, routes) = client
            .list_draft_models()
            .context("failed to list draft models")?;
        Ok(json!({
            "current_model": current,
            "routes": routes,
        }))
    }

    fn submit_task(&self, args: SubmitTaskArgs) -> Result<Value> {
        let task_id = args.task_id.trim().to_string();
        if task_id.is_empty() {
            bail!("task_id must not be empty");
        }
        if args.prompt.trim().is_empty() {
            bail!("prompt must not be empty");
        }
        let wait_dur = clamp_wait(args.wait_seconds);

        let existing_session_id = args
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let validated_working_dir = match args.working_dir.as_deref() {
            Some(dir) => Some(
                self.config
                    .validate_working_dir(dir)?
                    .to_string_lossy()
                    .into_owned(),
            ),
            None if existing_session_id.is_none() && !self.config.allowed_roots.is_empty() => {
                Some(self.config.allowed_roots[0].to_string_lossy().into_owned())
            }
            None => None,
        };

        if existing_session_id.is_some() && args.read_only == Some(true) {
            bail!(
                "read_only=true can only be applied when creating a new session (omit session_id)"
            );
        }

        let prompt_sha256 = sha256_hex(&args.prompt);

        // Critical section under in-process + OS file lock:
        // prevents duplicate submission across threads or processes for the same task_id.
        let lock = self.store.lock()?;
        let mut records = lock.load_all()?;

        if let Some(existing) = records.get(&task_id).cloned() {
            drop(lock);
            if existing.prompt_sha256 != prompt_sha256 {
                bail!(
                    "task_id '{task_id}' already exists for session '{}' with a different prompt; choose a new task_id",
                    existing.session_id
                );
            }
            if !existing.submitted {
                return self.inspect_ambiguous_submit(&task_id, &existing, true);
            }
            return self.inspect_session(
                Some(&task_id),
                &existing.session_id,
                Some(&existing),
                wait_dur,
                true,
            );
        }

        let client = self.connector.connect()?;
        let (session_id, initial_status) = if let Some(sid) = existing_session_id {
            let info = client
                .attach_session(&sid)
                .with_context(|| format!("failed to attach existing session '{sid}'"))?;
            if let Some(allowlist) = args.tool_allowlist {
                client
                    .configure_tools(
                        &sid,
                        ToolConfiguration {
                            enabled: Some(allowlist),
                            disabled: Vec::new(),
                            custom: Vec::new(),
                        },
                    )
                    .context("failed to configure tool_allowlist on existing session")?;
            }
            (info.session_id, info.status)
        } else {
            let info = client
                .create_session_with_options(CreateSessionOptions {
                    working_dir: validated_working_dir,
                    system_prompt: None,
                    read_only: args.read_only.unwrap_or(false),
                    tool_allowlist: args.tool_allowlist,
                })
                .context("failed to create Jcode session")?;
            (info.session_id, info.status)
        };

        if let Some(model) = args
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            client
                .set_model(&session_id, model)
                .with_context(|| format!("failed to set model '{model}'"))?;
        }
        if let Some(effort) = args
            .reasoning_effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            client
                .set_reasoning_effort(&session_id, effort)
                .with_context(|| format!("failed to set reasoning_effort '{effort}'"))?;
        }

        let pre_submit_msg_count = client
            .get_history(&session_id)
            .context("failed to read pre-submit history count")?
            .len();

        let mut record = TaskRecord {
            session_id: session_id.clone(),
            pre_submit_msg_count,
            submitted: false,
            prompt_sha256,
            created_at_ms: now_unix_ms(),
        };
        records.insert(task_id.clone(), record.clone());
        lock.save_all(&records)?;

        // Subscribe BEFORE SendMessage so MessageAccepted is never missed.
        let stream = client.events(Some(&session_id));
        client
            .notify(ApiRequest::SendMessage {
                session_id: session_id.clone(),
                content: args.prompt,
                system_reminder: None,
                images: Vec::new(),
                attachments: Vec::new(),
                no_reply: false,
                resume_cache_pause: false,
            })
            .context("failed to send SendMessage frame")?;

        let mut tracker = EventTracker::new(session_id.clone(), initial_status);
        let accepted = wait_for_accept(&stream, &mut tracker, ACCEPT_TIMEOUT);

        if !accepted {
            drop(lock);
            let history = fetch_optional_history(&client, &session_id);
            let runtime = fetch_optional_runtime_info(&client, &session_id);
            return Ok(build_task_response(
                Some(&task_id),
                &session_id,
                Some(&record),
                &tracker,
                history.as_deref(),
                runtime.as_ref(),
                None,
                false,
                true,
                Duration::ZERO,
            ));
        }

        record.submitted = true;
        records.insert(task_id.clone(), record.clone());
        lock.save_all(&records)?;
        drop(lock);

        if wait_dur > Duration::ZERO && !tracker.is_terminal_or_waiting() {
            wait_for_events(&stream, &mut tracker, wait_dur);
        }

        let history = fetch_optional_history(&client, &session_id);
        let runtime = fetch_optional_runtime_info(&client, &session_id);
        Ok(build_task_response(
            Some(&task_id),
            &session_id,
            Some(&record),
            &tracker,
            history.as_deref(),
            runtime.as_ref(),
            None,
            false,
            true,
            wait_dur,
        ))
    }

    fn get_task(&self, args: GetTaskArgs) -> Result<Value> {
        let wait_dur = clamp_wait(args.wait_seconds);
        let task_id = args
            .task_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let direct_sid = args
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        match (task_id, direct_sid) {
            (Some(tid), _) => {
                let record = self
                    .store
                    .get(tid)?
                    .with_context(|| format!("unknown task_id '{tid}'"))?;
                if !record.submitted {
                    return self.inspect_ambiguous_submit(tid, &record, false);
                }
                self.inspect_session(
                    Some(tid),
                    &record.session_id,
                    Some(&record),
                    wait_dur,
                    false,
                )
            }
            (None, Some(sid)) => self.inspect_session(None, sid, None, wait_dur, false),
            (None, None) => bail!("jcode_get_task requires task_id or session_id"),
        }
    }

    fn inspect_ambiguous_submit(
        &self,
        task_id: &str,
        record: &TaskRecord,
        reused_existing: bool,
    ) -> Result<Value> {
        let client = self.connector.connect()?;
        let stream = client.events(Some(&record.session_id));
        let (info, pending_ask_ids) = client
            .attach_session_with_pending_asks(&record.session_id)
            .with_context(|| {
                format!(
                    "failed to attach session '{}' while inspecting ambiguous task '{task_id}'",
                    record.session_id
                )
            })?;
        let mut tracker = EventTracker::new(record.session_id.clone(), info.status);
        drain_hydration(&stream, &mut tracker, HYDRATION_GRACE);
        let history = fetch_optional_history(&client, &record.session_id);
        let runtime = fetch_optional_runtime_info(&client, &record.session_id);
        Ok(build_task_response(
            Some(task_id),
            &record.session_id,
            Some(record),
            &tracker,
            history.as_deref(),
            runtime.as_ref(),
            pending_ask_ids.as_deref(),
            reused_existing,
            false,
            Duration::ZERO,
        ))
    }

    fn inspect_session(
        &self,
        task_id: Option<&str>,
        session_id: &str,
        record: Option<&TaskRecord>,
        wait_dur: Duration,
        reused_existing: bool,
    ) -> Result<Value> {
        let client = self.connector.connect()?;
        // Subscribe BEFORE attaching so hydration events (AskRequest, RoutingGate, ModelInfo) are captured.
        let stream = client.events(Some(session_id));
        let (info, pending_ask_ids) = client
            .attach_session_with_pending_asks(session_id)
            .with_context(|| format!("failed to attach session '{session_id}'"))?;

        let mut tracker = EventTracker::new(session_id.to_string(), info.status);
        drain_hydration(&stream, &mut tracker, HYDRATION_GRACE);

        let has_pending_ask_ids = pending_ask_ids.as_ref().is_some_and(|ids| !ids.is_empty());
        if wait_dur > Duration::ZERO
            && !tracker.is_terminal_or_waiting()
            && !has_pending_ask_ids
            && is_active_session_status(&tracker.session_status)
        {
            wait_for_events(&stream, &mut tracker, wait_dur);
        }

        let history = fetch_optional_history(&client, session_id);
        let runtime = fetch_optional_runtime_info(&client, session_id);
        Ok(build_task_response(
            task_id,
            session_id,
            record,
            &tracker,
            history.as_deref(),
            runtime.as_ref(),
            pending_ask_ids.as_deref(),
            reused_existing,
            false,
            wait_dur,
        ))
    }

    fn control_task(&self, args: ControlTaskArgs) -> Result<Value> {
        let task_id = args.task_id.trim();
        if task_id.is_empty() {
            bail!("task_id must not be empty");
        }
        let record = self
            .store
            .get(task_id)?
            .with_context(|| format!("unknown task_id '{task_id}'"))?;
        let client = self.connector.connect()?;
        client
            .attach_session(&record.session_id)
            .with_context(|| format!("failed to attach session '{}'", record.session_id))?;

        match args.action.as_str() {
            "steer" => {
                let message = args
                    .message
                    .as_deref()
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .context("action 'steer' requires a non-empty message")?;
                client
                    .soft_interrupt(&record.session_id, message, args.urgent.unwrap_or(false))
                    .context("soft_interrupt failed")?;
            }
            "queue" => {
                let message = args
                    .message
                    .as_deref()
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .context("action 'queue' requires a non-empty message")?;
                let prompt = QueuedPrompt {
                    client_id: format!("mcp-{}", Uuid::new_v4()),
                    content: message.to_string(),
                    images: Vec::new(),
                    attachments: Vec::new(),
                    mode: QueuedPromptMode::Queue,
                    active_skill: None,
                    editing: false,
                };
                client
                    .queue_prompt(&record.session_id, prompt)
                    .context("queue_prompt failed")?;
            }
            "cancel" => {
                client.cancel(&record.session_id).context("cancel failed")?;
            }
            "force_stop" => {
                client
                    .force_stop_turn(&record.session_id)
                    .context("force_stop_turn failed")?;
            }
            other => {
                bail!("invalid action '{other}'; expected one of: steer, queue, cancel, force_stop")
            }
        }

        Ok(json!({
            "ok": true,
            "task_id": task_id,
            "session_id": record.session_id,
            "action": args.action,
        }))
    }

    fn respond(&self, args: RespondArgs) -> Result<Value> {
        let task_id = args.task_id.trim();
        if task_id.is_empty() {
            bail!("task_id must not be empty");
        }
        let record = self
            .store
            .get(task_id)?
            .with_context(|| format!("unknown task_id '{task_id}'"))?;
        let client = self.connector.connect()?;
        client
            .attach_session(&record.session_id)
            .with_context(|| format!("failed to attach session '{}'", record.session_id))?;

        match args.kind.as_str() {
            "ask" => {
                let request_id = args
                    .request_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("kind 'ask' requires request_id")?;
                let response = if args.decline.unwrap_or(false) {
                    AskResponse {
                        answers: None,
                        fields: None,
                        revision: args.revision,
                    }
                } else {
                    let parsed = parse_ask_answers(args.answers)?;
                    AskResponse {
                        answers: Some(parsed),
                        fields: None,
                        revision: args.revision,
                    }
                };
                client
                    .respond_to_ask(&record.session_id, request_id, response)
                    .context("respond_to_ask failed")?;
                Ok(json!({
                    "ok": true,
                    "task_id": task_id,
                    "session_id": record.session_id,
                    "kind": "ask",
                    "request_id": request_id,
                    "declined": args.decline.unwrap_or(false),
                }))
            }
            "routing_gate" => {
                let gate_id = args
                    .gate_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context("kind 'routing_gate' requires gate_id")?;
                let choice_val = args
                    .choice
                    .context("kind 'routing_gate' requires choice object")?;
                let choice: RoutingGateChoice = serde_json::from_value(choice_val)
                    .context("invalid routing_gate choice payload")?;
                client
                    .answer_routing_gate(&record.session_id, gate_id, choice)
                    .context("answer_routing_gate failed")?;
                Ok(json!({
                    "ok": true,
                    "task_id": task_id,
                    "session_id": record.session_id,
                    "kind": "routing_gate",
                    "gate_id": gate_id,
                }))
            }
            other => bail!("invalid kind '{other}'; expected 'ask' or 'routing_gate'"),
        }
    }
}

fn fetch_optional_history(client: &JcodeClient, session_id: &str) -> Option<Vec<HistoryMessage>> {
    match client.get_history(session_id) {
        Ok(history) => Some(history),
        Err(err) => {
            eprintln!("jcode-mcp-bridge: failed to read history for '{session_id}': {err}");
            None
        }
    }
}

fn fetch_optional_runtime_info(client: &JcodeClient, session_id: &str) -> Option<RuntimeInfo> {
    match client.get_runtime_info(session_id) {
        Ok(info) => Some(info),
        Err(err) => {
            eprintln!("jcode-mcp-bridge: failed to read runtime info for '{session_id}': {err}");
            None
        }
    }
}

fn parse_ask_answers(raw: Option<Vec<Value>>) -> Result<Vec<AskAnswer>> {
    let items = raw.context("kind 'ask' requires answers array unless decline=true")?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(s) = item.as_str() {
            out.push(AskAnswer {
                selected: vec![s.to_string()],
                ..Default::default()
            });
        } else {
            let parsed: AskAnswer =
                serde_json::from_value(item).context("invalid AskAnswer entry in answers")?;
            out.push(parsed);
        }
    }
    Ok(out)
}

fn is_active_session_status(status: &str) -> bool {
    !matches!(status, "idle" | "attached" | "connected" | "detached" | "")
}

fn clamp_wait(wait_seconds: Option<f64>) -> Duration {
    let secs = wait_seconds.unwrap_or(0.0);
    if !secs.is_finite() || secs <= 0.0 {
        Duration::ZERO
    } else {
        Duration::from_secs_f64(secs.min(MAX_WAIT_SECS))
    }
}

#[derive(Debug, Default, Clone, Serialize)]
struct ModelRouteSummary {
    provider: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<String>,
    auth_method: Option<String>,
    account_label: Option<String>,
}

struct EventTracker {
    session_id: String,
    session_status: String,
    accepted: bool,
    turn_done: bool,
    turn_success: Option<bool>,
    stop_reason: Option<TurnStopReason>,
    stop_message: Option<String>,
    error: Option<String>,
    model_route: Option<ModelRouteSummary>,
    pending_asks: BTreeMap<String, Value>,
    pending_routing_gates: BTreeMap<String, Value>,
    pending_permissions: BTreeMap<String, Value>,
    tool_calls_count: usize,
    streamed_text: String,
}

impl EventTracker {
    fn new(session_id: String, initial_status: String) -> Self {
        Self {
            session_id,
            session_status: initial_status,
            accepted: false,
            turn_done: false,
            turn_success: None,
            stop_reason: None,
            stop_message: None,
            error: None,
            model_route: None,
            pending_asks: BTreeMap::new(),
            pending_routing_gates: BTreeMap::new(),
            pending_permissions: BTreeMap::new(),
            tool_calls_count: 0,
            streamed_text: String::new(),
        }
    }

    fn has_waiting_user(&self) -> bool {
        !self.pending_asks.is_empty()
            || !self.pending_routing_gates.is_empty()
            || !self.pending_permissions.is_empty()
    }

    fn is_terminal_or_waiting(&self) -> bool {
        self.turn_done || self.error.is_some() || self.has_waiting_user()
    }

    fn ingest(&mut self, event: ApiEvent) {
        match event {
            ApiEvent::MessageAccepted { session_id } if session_id == self.session_id => {
                self.accepted = true;
            }
            ApiEvent::SessionStatus {
                session_id, status, ..
            } if session_id == self.session_id => {
                // `attached` / `connected` are lifecycle notices emitted before the
                // authoritative `Attached` snapshot; never overwrite turn state with them.
                if matches!(status.as_str(), "attached" | "connected") {
                    return;
                }
                if is_active_session_status(&status) {
                    self.accepted = true;
                }
                self.session_status = status;
            }
            ApiEvent::ModelInfo {
                session_id,
                provider,
                model,
                reasoning_effort,
                auth_method,
                account_label,
            } if session_id == self.session_id => {
                self.model_route = Some(ModelRouteSummary {
                    provider,
                    model,
                    reasoning_effort,
                    auth_method,
                    account_label,
                });
            }
            ApiEvent::TextDelta {
                session_id, text, ..
            } if session_id == self.session_id => {
                self.accepted = true;
                self.streamed_text.push_str(&text);
            }
            ApiEvent::TextReplace {
                session_id, text, ..
            } if session_id == self.session_id => {
                self.accepted = true;
                self.streamed_text = text;
            }
            ApiEvent::ToolDone { session_id, .. } if session_id == self.session_id => {
                self.accepted = true;
                self.tool_calls_count += 1;
            }
            ApiEvent::AskRequest {
                session_id,
                request_id,
                tool_call_id,
                requester_label,
                questions,
                kind,
                revision,
                body,
                opened_by,
            } if session_id == self.session_id => {
                self.accepted = true;
                self.pending_asks.insert(
                    request_id.clone(),
                    json!({
                        "request_id": request_id,
                        "tool_call_id": tool_call_id,
                        "requester_label": requester_label,
                        "kind": kind,
                        "revision": revision,
                        "questions": questions,
                        "body": body,
                        "opened_by": opened_by,
                    }),
                );
            }
            ApiEvent::AskClosed {
                session_id,
                request_id,
                ..
            } if session_id == self.session_id => {
                self.pending_asks.remove(&request_id);
            }
            ApiEvent::RoutingGate {
                session_id,
                gate_id,
                reason,
                options,
                limit,
                wait,
            } if session_id == self.session_id => {
                self.accepted = true;
                self.pending_routing_gates.insert(
                    gate_id.clone(),
                    json!({
                        "gate_id": gate_id,
                        "reason": reason,
                        "options": options,
                        "limit": limit,
                        "wait": wait,
                    }),
                );
            }
            ApiEvent::RoutingGateClosed {
                session_id,
                gate_id,
            } if session_id == self.session_id => {
                self.pending_routing_gates.remove(&gate_id);
            }
            ApiEvent::PermissionRequest {
                session_id,
                request_id,
                tool_name,
                description,
            } if session_id == self.session_id => {
                self.accepted = true;
                self.pending_permissions.insert(
                    request_id.clone(),
                    json!({
                        "request_id": request_id,
                        "tool_name": tool_name,
                        "description": description,
                    }),
                );
            }
            ApiEvent::TurnStopped {
                session_id,
                reason,
                message,
                ..
            } if session_id == self.session_id => {
                self.accepted = true;
                self.stop_reason = Some(reason);
                self.stop_message = Some(message);
            }
            ApiEvent::TurnDone {
                session_id,
                success,
                stop_reason,
                ..
            } if session_id == self.session_id => {
                self.accepted = true;
                self.turn_done = true;
                self.turn_success = success;
                if stop_reason.is_some() {
                    self.stop_reason = stop_reason;
                }
                self.session_status = "idle".to_string();
            }
            ApiEvent::Error { code, message } => {
                self.error = Some(format!("{code:?}: {message}"));
            }
            _ => {}
        }
    }
}

fn wait_for_accept(stream: &EventStream, tracker: &mut EventTracker, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match stream.next_timeout(remaining) {
            Some(ev) => {
                tracker.ingest(ev);
                if tracker.accepted || tracker.error.is_some() {
                    return tracker.accepted;
                }
            }
            None => return false,
        }
    }
    tracker.accepted
}

fn drain_hydration(stream: &EventStream, tracker: &mut EventTracker, grace: Duration) {
    let deadline = Instant::now() + grace;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match stream.next_timeout(remaining.min(Duration::from_millis(40))) {
            Some(ev) => {
                tracker.ingest(ev);
            }
            None => break,
        }
    }
}

fn wait_for_events(stream: &EventStream, tracker: &mut EventTracker, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match stream.next_timeout(remaining) {
            Some(ev) => {
                tracker.ingest(ev);
                if tracker.is_terminal_or_waiting() {
                    break;
                }
            }
            None => break,
        }
    }
}

/// Pure task state classifier so edge cases (`ambiguous_submit`, `waiting_user`,
/// `unknown_completion`, `completed`, `cancelled`, `failed`, `running`, `submitted`)
/// are deterministic and directly unit-testable.
#[allow(clippy::too_many_arguments)]
pub fn classify_task_state(
    submitted: bool,
    pre_submit_msg_count: Option<usize>,
    has_waiting_user: bool,
    turn_done: bool,
    turn_success: Option<bool>,
    stop_reason: Option<TurnStopReason>,
    error: Option<&str>,
    session_status: &str,
    history: Option<&[HistoryMessage]>,
    just_submitted: bool,
    wait_dur: Duration,
) -> &'static str {
    if !submitted {
        return "ambiguous_submit";
    }
    if has_waiting_user {
        return "waiting_user";
    }
    if error.is_some() {
        return "failed";
    }
    if turn_done {
        if stop_reason == Some(TurnStopReason::Interrupted) {
            return "cancelled";
        }
        if turn_success == Some(false) || stop_reason.is_some() {
            return "failed";
        }
        return "completed";
    }
    if is_active_session_status(session_status) {
        return if just_submitted && wait_dur.is_zero() {
            "submitted"
        } else {
            "running"
        };
    }
    if just_submitted && wait_dur.is_zero() {
        return "submitted";
    }
    // Session is idle and we did not observe TurnDone live on this connection.
    // Check persisted transcript after pre_submit_msg_count to distinguish
    // verified completion (`response_stats` present on trailing assistant message)
    // from `unknown_completion`.
    if let Some(messages) = history {
        let start = pre_submit_msg_count.unwrap_or(0).min(messages.len());
        let new_msgs = &messages[start..];
        if let Some(last_conv) = new_msgs
            .iter()
            .rev()
            .find(|m| matches!(m.role.as_str(), "user" | "assistant" | "tool"))
            && last_conv.role == "assistant"
            && last_conv.response_stats.is_some()
        {
            return "completed";
        }
    }
    "unknown_completion"
}

#[allow(clippy::too_many_arguments)]
fn build_task_response(
    task_id: Option<&str>,
    session_id: &str,
    record: Option<&TaskRecord>,
    tracker: &EventTracker,
    history: Option<&[HistoryMessage]>,
    runtime: Option<&jcode_sdk::RuntimeInfo>,
    pending_ask_ids: Option<&[String]>,
    reused_existing: bool,
    just_submitted: bool,
    wait_dur: Duration,
) -> Value {
    let submitted = record.is_none_or(|r| r.submitted);
    let pre_submit_msg_count = record.map(|r| r.pre_submit_msg_count);
    let has_waiting_user =
        tracker.has_waiting_user() || pending_ask_ids.is_some_and(|ids| !ids.is_empty());

    let state = classify_task_state(
        submitted,
        pre_submit_msg_count,
        has_waiting_user,
        tracker.turn_done,
        tracker.turn_success,
        tracker.stop_reason,
        tracker.error.as_deref(),
        &tracker.session_status,
        history,
        just_submitted,
        wait_dur,
    );

    let current_msg_count = history.map(<[HistoryMessage]>::len);
    let final_text = extract_final_assistant_text(history, pre_submit_msg_count)
        .or_else(|| (!tracker.streamed_text.is_empty()).then(|| tracker.streamed_text.clone()));

    let model_route = runtime
        .map(|rt| ModelRouteSummary {
            provider: rt.provider.clone(),
            model: rt.model.clone(),
            reasoning_effort: rt.reasoning_effort.clone(),
            auth_method: rt.auth_method.clone(),
            account_label: rt.account_label.clone(),
        })
        .or_else(|| tracker.model_route.clone());

    let mut note: Option<String> = None;
    if state == "ambiguous_submit" {
        let delta_hint = match (pre_submit_msg_count, current_msg_count) {
            (Some(pre), Some(cur)) if cur > pre => format!(
                "Message count increased ({pre} -> {cur}), so the prompt may have landed before the previous submit recorded acceptance. Inspect transcript or poll before creating a new task_id."
            ),
            (Some(pre), Some(cur)) => format!(
                "Message count has not increased ({pre} -> {cur}, session_status='{}'). Submission was not confirmed; refusing to auto-resubmit.",
                tracker.session_status
            ),
            _ => "Submission acceptance was not confirmed; refusing to auto-resubmit.".to_string(),
        };
        note = Some(delta_hint);
    } else if state == "unknown_completion" {
        note = Some(
            "Session is idle but neither a live TurnDone nor persisted completion response_stats were observed after pre_submit_msg_count; stop reason cannot be verified."
                .to_string(),
        );
    } else if state == "waiting_user" {
        note = Some(
            "Session is waiting for explicit human input/approval; answer via jcode_respond (never auto-approved)."
                .to_string(),
        );
    }

    json!({
        "task_id": task_id,
        "session_id": session_id,
        "state": state,
        "reused_existing": reused_existing,
        "submitted": submitted,
        "session_status": tracker.session_status,
        "pre_submit_msg_count": pre_submit_msg_count,
        "current_msg_count": current_msg_count,
        "model_route": model_route,
        "final_text": final_text,
        "stop_reason": tracker.stop_reason,
        "stop_message": tracker.stop_message,
        "error": tracker.error,
        "tool_calls_count": tracker.tool_calls_count,
        "pending_asks": tracker.pending_asks.values().collect::<Vec<_>>(),
        "pending_routing_gates": tracker.pending_routing_gates.values().collect::<Vec<_>>(),
        "pending_permissions": tracker.pending_permissions.values().collect::<Vec<_>>(),
        "pending_ask_ids": pending_ask_ids,
        "note": note,
    })
}

fn extract_final_assistant_text(
    history: Option<&[HistoryMessage]>,
    pre_submit_msg_count: Option<usize>,
) -> Option<String> {
    let messages = history?;
    let start = pre_submit_msg_count.unwrap_or(0).min(messages.len());
    messages[start..]
        .iter()
        .rev()
        .find(|m| m.role == "assistant" && !m.content.trim().is_empty())
        .map(|m| m.content.clone())
}

#[derive(Debug, Deserialize)]
struct ListSessionsArgs {
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    include_archived: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct ListModelsArgs {
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SubmitTaskArgs {
    task_id: String,
    prompt: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    working_dir: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    read_only: Option<bool>,
    #[serde(default)]
    tool_allowlist: Option<Vec<String>>,
    #[serde(default)]
    wait_seconds: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct GetTaskArgs {
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    wait_seconds: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct ControlTaskArgs {
    task_id: String,
    action: String,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    urgent: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct RespondArgs {
    task_id: String,
    kind: String,
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    revision: Option<u64>,
    #[serde(default)]
    answers: Option<Vec<Value>>,
    #[serde(default)]
    decline: Option<bool>,
    #[serde(default)]
    gate_id: Option<String>,
    #[serde(default)]
    choice: Option<Value>,
}

/// MCP tool catalog (6 tools).
pub fn tool_schemas() -> Value {
    json!([
        {
            "name": "jcode_list_sessions",
            "description": "List persisted/live Jcode sessions visible to the local runtime.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "description": "Maximum number of newest sessions to return." },
                    "include_archived": { "type": "boolean", "description": "Include archived sessions (default false)." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "jcode_list_models",
            "description": "List available Jcode model routes (draft catalog if session_id is omitted, or session-scoped runtime info/models).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "Optional existing Jcode session ID." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "jcode_submit_task",
            "description": "Idempotently submit a task to Jcode keyed by task_id (reconnecting without duplication on retry). NOTE: --allowed-root working_dir validation, read_only, and tool_allowlist are operational guardrails, NOT an OS security sandbox. Never auto-approves AskRequest or RoutingGate prompts.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Caller-chosen idempotency key for this task." },
                    "prompt": { "type": "string", "description": "Prompt text to send to Jcode." },
                    "session_id": { "type": "string", "description": "Optional existing session ID to continue; creates a new session if omitted." },
                    "working_dir": { "type": "string", "description": "Working directory for a new session (must be inside --allowed-root)." },
                    "model": { "type": "string", "description": "Optional model route ID from jcode_list_models." },
                    "reasoning_effort": { "type": "string", "description": "Optional reasoning effort level (e.g. low, medium, high)." },
                    "read_only": { "type": "boolean", "description": "Restrict a new session to read-only inspection tools (guardrail only, not an OS sandbox)." },
                    "tool_allowlist": { "type": "array", "items": { "type": "string" }, "description": "Explicit tool names allowed for the session (guardrail only, not an OS sandbox)." },
                    "wait_seconds": { "type": "number", "minimum": 0, "maximum": 300, "description": "Optional seconds to wait for completion or user gate before returning (default 0)." }
                },
                "required": ["task_id", "prompt"],
                "additionalProperties": false
            }
        },
        {
            "name": "jcode_get_task",
            "description": "Inspect or wait on a Jcode task/session, surfacing completed results, waiting_user gates (AskRequest/RoutingGate), ambiguous_submit, or unknown_completion honestly.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Task ID previously submitted via jcode_submit_task." },
                    "session_id": { "type": "string", "description": "Direct Jcode session ID (used if task_id is omitted)." },
                    "wait_seconds": { "type": "number", "minimum": 0, "maximum": 300, "description": "Optional seconds to wait while active before returning (default 0)." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "jcode_control_task",
            "description": "Control an active Jcode task: steer (soft_interrupt), queue (persistent queue), cancel, or force_stop.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Task ID to control." },
                    "action": { "type": "string", "enum": ["steer", "queue", "cancel", "force_stop"], "description": "Control action to execute." },
                    "message": { "type": "string", "description": "Message text (required for steer and queue)." },
                    "urgent": { "type": "boolean", "description": "For steer: inject urgently between tool calls." }
                },
                "required": ["task_id", "action"],
                "additionalProperties": false
            }
        },
        {
            "name": "jcode_respond",
            "description": "Submit an explicit human response to a pending AskRequest or RoutingGate surfaced with state='waiting_user'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "Task ID waiting on user input." },
                    "kind": { "type": "string", "enum": ["ask", "routing_gate"], "description": "Type of pending user prompt." },
                    "request_id": { "type": "string", "description": "For kind='ask': the AskRequest request_id." },
                    "revision": { "type": "integer", "minimum": 0, "description": "For kind='ask': optional revision echoed from AskRequest." },
                    "answers": { "type": "array", "description": "For kind='ask': positional list of AskAnswer objects ({selected, other?, comments?}) or plain strings." },
                    "decline": { "type": "boolean", "description": "For kind='ask': decline/dismiss the ask prompt." },
                    "gate_id": { "type": "string", "description": "For kind='routing_gate': the RoutingGate gate_id." },
                    "choice": { "type": "object", "description": "For kind='routing_gate': RoutingGateChoice object (e.g. {kind:'switch', account:'...'}, {kind:'wait'}, {kind:'cancel'})." }
                },
                "required": ["task_id", "kind"],
                "additionalProperties": false
            }
        }
    ])
}
