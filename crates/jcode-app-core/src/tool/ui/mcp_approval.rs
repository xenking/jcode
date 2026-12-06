//! Human approval for MCP calls, opt in per server (`approval = "annotations"`).
//!
//! The decision whether a call needs a yes lives with the tool
//! ([`jcode_tool_core::Tool::mcp_approval`]). This module asks the person and
//! enforces the answer. It sits in the registry's dispatch path, so a call made
//! directly, through `batch`, or from a `codemode` program meets the same gate.
//! The model cannot answer for the user: the request id is classed as a human
//! approval ([`crate::protocol::AskKind::is_human_approval`]), which the Desktop
//! automation tool and TUI key injection refuse to answer.
//!
//! Every call asks, with the tool name and its arguments in front of the user,
//! unless the user answered "Always allow this tool" (or "... every tool on
//! this server"), which records an `approve_free` entry in the MCP config file
//! the server comes from (see [`crate::mcp::approvals`]). A session with no
//! attached client waits a bounded time for one to attach, then is refused
//! with an error that says how to allow the tool. A swarm worker has no client:
//! its card goes to the nearest client up its spawn chain, in practice the
//! root session's (see [`super::interactive::ask`]; never to a coordinator
//! model), and that client's answer resolves the call.

use super::ToolContext;
use super::interactive::{self, AskFailure, AskRequest};
use crate::mcp::approvals::{self, Grant};
use crate::protocol::{ApprovalChoice, AskKind, AskOption, AskQuestion, AskResponse, ToolApproval};
use anyhow::Result;
use jcode_tool_core::McpApprovalRequest;
use serde_json::Value;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

const ALLOW: &str = ApprovalChoice::AllowOnce.label();
const ALWAYS_TOOL: &str = ApprovalChoice::AlwaysAllowTool.label();

/// How long a session with no attached client waits for one before the call is
/// refused. `0` refuses at once (headless batch runs).
const ATTACH_WAIT_ENV: &str = "JCODE_MCP_APPROVAL_ATTACH_WAIT_SECS";
const DEFAULT_ATTACH_WAIT: Duration = Duration::from_secs(30);

fn attach_wait() -> Duration {
    match std::env::var(ATTACH_WAIT_ENV) {
        Ok(raw) => match raw.trim().parse() {
            Ok(secs) => Duration::from_secs(secs),
            Err(_) => DEFAULT_ATTACH_WAIT,
        },
        Err(_) => DEFAULT_ATTACH_WAIT,
    }
}

/// What the user chose. Only the exact option labels the card offers count;
/// anything else, including a free-text answer, is a denial.
pub(super) fn decision(response: &AskResponse) -> ApprovalChoice {
    let Some(answers) = &response.answers else {
        return ApprovalChoice::Deny;
    };
    match answers.as_slice() {
        [answer] if answer.other.is_none() => match answer.selected.as_slice() {
            [choice] => ApprovalChoice::from_label(choice).unwrap_or(ApprovalChoice::Deny),
            _ => ApprovalChoice::Deny,
        },
        _ => ApprovalChoice::Deny,
    }
}

fn decision_label(choice: ApprovalChoice) -> &'static str {
    match choice {
        ApprovalChoice::Deny | ApprovalChoice::NotNow => "denied",
        ApprovalChoice::AllowForSession => "allowed_for_session",
        ApprovalChoice::AllowOnce => "allowed_once",
        ApprovalChoice::AlwaysAllowTool => "allowed_always_tool",
        ApprovalChoice::AlwaysAllowServer => "allowed_always_server",
    }
}

fn log_line(
    outcome: &str,
    ctx: &ToolContext,
    request: &McpApprovalRequest,
    routed_to: Option<&str>,
) -> String {
    let routed = routed_to.map_or_else(String::new, |root| format!(" routed_to={root}"));
    format!(
        "MCP_APPROVAL outcome={outcome} session={}{routed} server={} tool={}",
        ctx.session_id, request.server, request.tool
    )
}

fn log(outcome: &str, ctx: &ToolContext, request: &McpApprovalRequest, routed_to: Option<&str>) {
    crate::logging::info(&log_line(outcome, ctx, request, routed_to));
}

/// Why the gate refused a call. It rides in the error chain so the codemode
/// receipt can show a safe category without echoing the message.
#[derive(Debug)]
pub(crate) struct Refusal {
    pub(crate) category: &'static str,
    message: String,
}

impl Refusal {
    fn error(category: &'static str, message: String) -> anyhow::Error {
        anyhow::Error::new(Self { category, message })
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refusal {}

/// Longest rendering of the arguments shown to the user.
const MAX_ARGUMENT_CHARS: usize = 800;

tokio::task_local! {
    /// Clock of the `codemode` run this call belongs to. The wait for a person
    /// is added to it so the script's wall-clock limit does not run while a
    /// human decides.
    pub(crate) static HUMAN_WAIT: Arc<jcode_codemode::PauseClock>;
}

/// The answers, in the order the card shows them. Each fits one line of an
/// 80-column terminal next to the picker's `› 4. ` prefix, so none is cut.
/// A call the server gates (`approval = "server"`) offers no "always allow".
fn card_choices(every_time: bool) -> Vec<ApprovalChoice> {
    let mut choices = vec![ApprovalChoice::Deny, ApprovalChoice::AllowOnce];
    if !every_time {
        choices.push(ApprovalChoice::AllowForSession);
        choices.push(ApprovalChoice::AlwaysAllowTool);
        choices.push(ApprovalChoice::AlwaysAllowServer);
    }
    choices
}

fn card_option(choice: ApprovalChoice) -> AskOption {
    let description = match choice {
        ApprovalChoice::Deny | ApprovalChoice::NotNow => "Do not run this call",
        ApprovalChoice::AllowForSession => "Allow this tool in this session only",
        ApprovalChoice::AllowOnce => "Run this one call only",
        ApprovalChoice::AlwaysAllowTool | ApprovalChoice::AlwaysAllowServer => {
            "Run it now; never ask again"
        }
    };
    AskOption {
        label: choice.label().into(),
        description: Some(description.into()),
    }
}

/// Ask for a yes to one call, or fail. The arguments are shown as given, minus
/// the harness's own flags.
pub(crate) async fn require(
    ctx: &ToolContext,
    request: &McpApprovalRequest,
) -> Result<Option<String>> {
    require_within(ctx, request, attach_wait()).await
}

/// [`require`] with an explicit bound on the wait for a client to attach.
async fn require_within(
    ctx: &ToolContext,
    request: &McpApprovalRequest,
    wait: Duration,
) -> Result<Option<String>> {
    prepare(ctx.clone(), request.clone(), wait).await?.await
}

pub(crate) struct PreparedApproval {
    input: Value,
    request: McpApprovalRequest,
    answer: Pin<Box<dyn Future<Output = Result<Option<String>>> + Send>>,
}

impl PreparedApproval {
    pub(crate) async fn new(ctx: ToolContext, input: Value, request: McpApprovalRequest) -> Self {
        let answer = prepare(ctx, request.clone(), attach_wait()).await;
        let answer = Box::pin(async move { answer?.await });
        Self {
            input,
            request,
            answer,
        }
    }
}

tokio::task_local! {
    pub(crate) static PREPARED: std::cell::RefCell<Option<PreparedApproval>>;
}

async fn prepare(
    ctx: ToolContext,
    request: McpApprovalRequest,
    wait: Duration,
) -> Result<impl Future<Output = Result<Option<String>>> + use<>> {
    let McpApprovalRequest {
        server,
        tool,
        arguments,
        every_time,
        ..
    } = &request;
    // A swarm worker has no client; its approvals go to the nearest client up
    // its spawn chain (see `interactive::ask`).
    let info = interactive::spawn_info(&ctx.session_id).await;
    let worker = (!info.ancestors.is_empty())
        .then(|| interactive::worker_name(&ctx.session_id, info.label.as_deref()));
    let who = worker
        .as_ref()
        .map_or_else(String::new, |name| format!("Worker \"{name}\": "));
    let chain = info.ancestors;
    let choices = card_choices(*every_time);
    let questions = vec![AskQuestion {
        question: format!(
            "{who}Allow MCP tool \"{tool}\" on server \"{server}\" with arguments {}?",
            render_arguments(arguments)
        ),
        header: Some("MCP approval".into()),
        options: choices.iter().copied().map(card_option).collect(),
        multi_select: false,
        allow_other: false,
        approval: Some(ToolApproval {
            server: server.clone(),
            tool: tool.clone(),
            arguments: shown_arguments(arguments),
            worker,
            choices,
        }),
    }];
    let kind = if chain.is_empty() {
        AskKind::McpApproval
    } else {
        AskKind::WorkerMcpApproval
    };
    let call = format!("mcp-approval-{}", uuid::Uuid::new_v4());
    log("asked", &ctx, &request, chain.last().map(String::as_str));
    // The wait sits inside the parked ask, like the question itself, so a
    // reload does not wait for a person who is not there.
    let scope = (!*every_time).then(|| Scope::from(&request));
    let answer = interactive::prepare_mcp_ask(
        AskRequest {
            requester: ctx.session_id.clone(),
            call,
            questions,
            kind,
            chain: Some(chain.clone()),
            direct: ctx.stdin_request_tx.clone(),
            attach_wait: Some(wait),
            parks_turn: true,
        },
        interactive::approval_note_body(),
        scope,
        &ctx,
        &request,
    )
    .await?;
    Ok(async move {
        let started = Instant::now();
        let response = answer.await.map(|answer| answer.response);
        process_reply(&ctx, &request, &chain, wait, started, response)
    })
}

pub(super) async fn authorize(
    ctx: &ToolContext,
    input: &Value,
    request: Option<McpApprovalRequest>,
    prepared: Option<PreparedApproval>,
) -> Result<Option<String>> {
    if let Some(prepared) = prepared.filter(|prepared| {
        prepared.input == *input
            && request
                .as_ref()
                .is_none_or(|request| prepared.request == *request)
    }) {
        return prepared.answer.await;
    }
    match request {
        Some(request) => require(ctx, &request).await,
        None if interactive::has_mcp_replay(
            &ctx.session_id,
            &ctx.message_id,
            &ctx.tool_call_id,
        ) =>
        {
            anyhow::bail!("MCP policy changed while waiting for approval. Reissue the tool call.")
        }
        None => Ok(None),
    }
}

fn process_reply(
    ctx: &ToolContext,
    request: &McpApprovalRequest,
    chain: &[String],
    wait: Duration,
    started: Instant,
    response: Result<AskResponse, AskFailure>,
) -> Result<Option<String>> {
    let McpApprovalRequest {
        server,
        tool,
        every_time,
        ..
    } = request;
    // Outside a turn there is no wait clock to charge; that is not an error.
    if HUMAN_WAIT
        .try_with(|clock| clock.add(started.elapsed()))
        .is_err()
    {
        crate::logging::debug("MCP approval wait was not charged to a turn clock");
    }
    let routed_to = chain.last().map(String::as_str);
    let response = match response {
        Err(AskFailure::NoClient) => {
            log("refused_no_client", ctx, request, routed_to);
            let nobody = match chain.last() {
                Some(root) => format!(
                    "session {} and its root session {root} have no attached client",
                    ctx.session_id
                ),
                None => format!("session {} has no attached client", ctx.session_id),
            };
            if *every_time {
                return Err(Refusal::error(
                    "Needs a human yes",
                    format!(
                        "MCP server '{server}' requires a human yes for this call to '{tool}' \
                         (`approval = \"server\"`): it runs only after a person answers \"{ALLOW}\", \
                         and {nobody}, so the call was refused. No grant can change that."
                    ),
                ));
            }
            return Err(Refusal::error(
                "Needs a human yes",
                format!(
                    "MCP tool '{tool}' on server '{server}' needs a human yes (approval = \"annotations\") \
                     but {nobody} (headless run or swarm worker; waited {}s), so the call was refused. \
                     To run it unattended: `jcode mcp approvals allow {server} {tool}` \
                     (or `jcode mcp approvals allow {server}` for every tool on the server), \
                     or answer \"{ALWAYS_TOOL}\" when it asks in an attached session.",
                    wait.as_secs()
                ),
            ));
        }
        Err(AskFailure::ApprovalNotSaved(error)) => {
            return Err(Refusal::error("Approval not saved", error));
        }
        Err(error) => {
            log("no_answer", ctx, request, routed_to);
            return Err(Refusal::error(
                "No answer to the prompt",
                format!(
                    "MCP tool '{tool}' on server '{server}' was not approved: no answer ({error:#}). \
                     The call did not run."
                ),
            ));
        }
        Ok(response) => response,
    };
    let mut choice = decision(&response);
    if !card_choices(*every_time).contains(&choice) {
        choice = ApprovalChoice::Deny;
    }
    log(decision_label(choice), ctx, request, routed_to);
    let note = response.approval_note();
    if choice == ApprovalChoice::Deny {
        let mut message = format!(
            "MCP tool '{tool}' on server '{server}' was denied by the user. The call did not run; \
             do not retry it unless the user asks."
        );
        interactive::append_approval_note(&mut message, note);
        return Err(Refusal::error("Denied by the user", message));
    }
    Ok(note.map(str::to_owned))
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Scope {
    pub project_dir: Option<PathBuf>,
    pub server: String,
    pub tool: String,
}

impl From<&McpApprovalRequest> for Scope {
    fn from(request: &McpApprovalRequest) -> Self {
        Self {
            project_dir: request.project_dir.clone(),
            server: request.server.clone(),
            tool: request.tool.clone(),
        }
    }
}

impl Scope {
    fn session_path(session: &str) -> Result<PathBuf> {
        anyhow::ensure!(
            !session.is_empty()
                && session
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
            "invalid session ID for approval grant"
        );
        Ok(crate::session::session_path(session)?.with_extension("mcp-session-grants"))
    }

    fn session_grants(path: &std::path::Path) -> Result<Vec<Self>> {
        match std::fs::read(path) {
            Ok(raw) => Ok(serde_json::from_slice(&raw)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn already_granted(&self, session: &str) -> bool {
        Self::session_path(session)
            .and_then(|path| Self::session_grants(&path))
            .is_ok_and(|grants| grants.contains(self))
            || approvals::locate(self.project_dir.as_deref(), &self.server).is_some_and(|located| {
                use crate::mcp::McpApproval;
                located.config.approval == McpApproval::Annotations
                    && located
                        .config
                        .approve_free
                        .iter()
                        .any(|tool| tool == &self.tool || tool == approvals::ALL_TOOLS)
            })
    }

    pub fn save(&self, session: &str, choice: ApprovalChoice) -> Result<()> {
        match choice {
            ApprovalChoice::AllowForSession => {
                let path = Self::session_path(session)?;
                let mut grants = Self::session_grants(&path)?;
                if !grants.contains(self) {
                    grants.push(self.clone());
                    crate::storage::write_bytes(&path, &serde_json::to_vec(&grants)?)?;
                }
            }
            ApprovalChoice::AlwaysAllowTool | ApprovalChoice::AlwaysAllowServer => {
                let grant = if choice == ApprovalChoice::AlwaysAllowTool {
                    Grant::Tool(&self.tool)
                } else {
                    Grant::Server
                };
                approvals::grant(self.project_dir.as_deref(), &self.server, grant)?;
            }
            _ => {}
        }
        Ok(())
    }
}

/// The arguments as the user is shown them: without the harness's own flags.
fn shown_arguments(input: &Value) -> Value {
    let mut shown = input.clone();
    if let Some(object) = shown.as_object_mut() {
        object.remove(jcode_tool_core::ACCEPT_LARGE_OUTPUT_KEY);
        object.remove("intent");
    }
    shown
}

/// The arguments on one line, for the prose fallback: the ask pickers flatten
/// line breaks, so pretty JSON would run together.
fn render_arguments(input: &Value) -> String {
    let text = shown_arguments(input).to_string();
    if text.chars().count() <= MAX_ARGUMENT_CHARS {
        return text;
    }
    let cut: String = text.chars().take(MAX_ARGUMENT_CHARS).collect();
    format!("{cut}... (truncated, {} chars total)", text.chars().count())
}

#[cfg(test)]
#[path = "mcp_approval_tests/mod.rs"]
mod tests;
