//! `applet` tool: mount declarative native UI (agent applets) into the session.
use super::{Tool, ToolContext, ToolOutput};
use crate::applets::{Home, OwnerWait, OwnerWaitOutcome};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use jcode_applet_types::{
    Anchor, AssetDecl, Document, Instance, Lifetime, PatchOp, Placement, Scope, View,
    agent::{self, AgentApplets},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::sync::Notify;

/// Cap on agent-facing action message size.
const MAX_ACTION_MESSAGE: usize = 4000;

const OWNER_WAIT_MAX_SECONDS: u64 = 3600;
static OWNER_ACTION: LazyLock<Notify> = LazyLock::new(Notify::new);

pub(crate) fn wake_owner_waits() {
    OWNER_ACTION.notify_waiters();
}

pub(crate) fn clear_completed_wait(session_id: &str, call_id: &str, name: &str, input: &Value) {
    if waits_for_action(name, input)
        && let Err(error) = crate::applets::clear_owner_wait(session_id, call_id)
    {
        crate::logging::warn(&format!(
            "Could not retire a committed applet wait in {session_id}: {error}"
        ));
    }
}

pub(crate) fn awaits_owner_input(name: &str, input: &Value) -> bool {
    jcode_session_types::is_ask_tool(name) || waits_for_action(name, input)
}

fn waits_for_action(name: &str, input: &Value) -> bool {
    name == "applet"
        && input.get("wait").and_then(Value::as_bool) == Some(true)
        && match input.get("action") {
            None | Some(Value::Null) => true,
            Some(action) => matches!(action.as_str(), Some("mount" | "update" | "patch" | "move")),
        }
}

async fn owner_result(
    ctx: &ToolContext,
    id: &str,
    revision: u64,
    remaining: Duration,
) -> Result<ToolOutput> {
    let recoverable = ctx.execution_mode == crate::tool::ToolExecutionMode::AgentTurn
        && ctx.root_invocation_id() == ctx.tool_call_id;
    let wait = wait_for_owner(ctx, id, revision, remaining, recoverable);
    if recoverable {
        crate::turn_activity::global()
            .wait_for_ask(&ctx.session_id, &ctx.tool_call_id, wait)
            .await
    } else {
        wait.await
    }
}

async fn wait_for_owner(
    ctx: &ToolContext,
    id: &str,
    revision: u64,
    remaining: Duration,
    recoverable: bool,
) -> Result<ToolOutput> {
    let deadline = tokio::time::Instant::now() + remaining;
    let summary = format!("Applet `{id}` revision {revision}.");
    let interrupted = async {
        if recoverable {
            std::future::pending::<()>().await;
        }
        match &ctx.graceful_shutdown_signal {
            Some(signal) if !signal.is_set() => signal.notified().await,
            Some(_) => {}
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(interrupted);
    let message = loop {
        let changed = OWNER_ACTION.notified();
        let Some((_, wait)) =
            crate::applets::owner_wait_for_call(&ctx.session_id, &ctx.tool_call_id)?
        else {
            break "The owner wait ended.".to_owned();
        };
        match wait.outcome {
            OwnerWaitOutcome::Answered(message) => break message,
            OwnerWaitOutcome::Closed => break "The owner closed the applet.".to_owned(),
            OwnerWaitOutcome::Expired => {
                break "No user action before the wait ended. Later actions arrive as `[applet action]` messages.".to_owned();
            }
            OwnerWaitOutcome::Pending => {}
        }
        tokio::select! {
            _ = changed => {},
            _ = tokio::time::sleep_until(deadline) => {
                crate::applets::expire_owner_wait(&ctx.session_id, &ctx.tool_call_id)?;
            }
            _ = &mut interrupted => {
                crate::applets::clear_owner_wait(&ctx.session_id, &ctx.tool_call_id)?;
                bail!("applet owner wait interrupted");
            },
        }
    };
    if !recoverable {
        crate::applets::clear_owner_wait(&ctx.session_id, &ctx.tool_call_id)?;
    }
    Ok(ToolOutput::new(format!("{summary}\n{message}")).with_title("applet"))
}

fn cap(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push('…');
    }
    s
}

/// Agent-facing text for a user action.
pub fn format_action_message(
    instance: &str,
    title: &str,
    action: &jcode_applet_types::Action,
    state: &Value,
    source_key: Option<&str>,
) -> String {
    let args = if action.args.is_null() {
        "{}".to_string()
    } else {
        cap(action.args.to_string(), 1500)
    };
    let mut out = format!(
        "[applet action] instance `{instance}` ({}): `{}` args {args}",
        serde_json::to_string(title).unwrap_or_default(),
        action.action,
    );
    if let Some(key) = source_key {
        out.push_str(&format!(" from `{key}`"));
    }
    out.push_str(&format!("\nstate: {}", cap(state.to_string(), 2000)));
    cap(out, MAX_ACTION_MESSAGE)
}

/// Publish a session's applets snapshot to its clients.
pub fn publish(session_id: &str, snapshot: AgentApplets) {
    crate::applets::publish(session_id, snapshot);
}

/// Short, session-local id: slug of `title` plus 4 hex digits.
pub fn generate_instance_id(title: &str) -> String {
    let mut slug = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
        if slug.len() >= 24 {
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    let slug = if slug.is_empty() { "applet" } else { slug };
    format!("{slug}-{:04x}", rand::random::<u16>())
}

#[derive(Default)]
pub struct AppletTool;

impl AppletTool {
    pub fn new() -> Self {
        Self
    }
}

#[derive(Deserialize)]
struct AppletInput {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    instance: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    view: Option<Value>,
    #[serde(default)]
    express: Option<String>,
    #[serde(default)]
    state: Option<Value>,
    #[serde(default)]
    assets: Option<Vec<AssetDecl>>,
    #[serde(default)]
    placement: Option<Value>,
    #[serde(default)]
    lifetime: Option<Lifetime>,
    #[serde(default)]
    ops: Option<Vec<PatchOp>>,
    #[serde(default)]
    base_revision: Option<u64>,
    #[serde(default)]
    timeout_seconds: Option<u64>,
}

/// Resolve a placement for `home`. A card shown away from its worker cannot
/// sit on the worker's tool call, so inline placements there pin at the end of
/// the showing session's transcript.
fn resolve_placement(raw: Option<&Value>, ctx: &ToolContext, home: &Home<'_>) -> Result<Placement> {
    let session = home.shown_in;
    let default_anchor = || {
        if home.is_forwarded() {
            Anchor::End
        } else {
            Anchor::ToolCall {
                call_id: ctx.tool_call_id.clone(),
            }
        }
    };
    let inline = |anchor: Anchor| Placement::Inline {
        session_id: session.to_owned(),
        anchor,
    };
    let Some(raw) = raw.filter(|v| !v.is_null()) else {
        return Ok(inline(default_anchor()));
    };
    if let Some(s) = raw.as_str() {
        return Ok(match s {
            "inline" => inline(default_anchor()),
            "end" => inline(Anchor::End),
            "panel" => Placement::Panel {
                open: Default::default(),
            },
            "sidebar" => Placement::Sidebar,
            "overlay" => Placement::Overlay {
                corner: Default::default(),
            },
            "composer" => Placement::Composer {
                session_id: session.to_owned(),
            },
            other => bail!(
                "unknown placement {other:?}; use inline, end, panel, sidebar, overlay, composer, or an object"
            ),
        });
    }
    let mut obj = raw
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow!("placement must be a string or object"))?;
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("inline")
        .to_string();
    let kind = kind.as_str();
    obj.insert("kind".into(), json!(kind));
    if matches!(kind, "inline" | "composer") {
        if let Some(target) = obj.get("session_id") {
            anyhow::ensure!(
                target.as_str() == Some(ctx.session_id.as_str())
                    || target.as_str() == Some(session),
                "applet placement must belong to the current session"
            );
        }
        obj.insert("session_id".into(), json!(session));
    }
    if kind == "inline"
        && (!obj.contains_key("anchor")
            || (home.is_forwarded() && obj["anchor"]["kind"] == "tool_call"))
    {
        obj.insert("anchor".into(), serde_json::to_value(default_anchor())?);
    }
    serde_json::from_value(Value::Object(obj)).context("invalid placement")
}

/// The title a card shows: a worker's card names the worker, as its
/// questions do when they are shown away from it.
fn shown_title(worker: Option<&str>, title: String) -> String {
    match worker {
        Some(worker) => format!("Worker \"{worker}\": {title}"),
        None => title,
    }
}

fn parse_view(view: Value) -> Result<View> {
    // Tool errors are shown with `{}`, which drops `.context` causes, so the
    // serde reason goes in the message itself. Without it the agent can only
    // guess which node or field is wrong.
    serde_json::from_value(view).map_err(|error| {
        anyhow!("invalid view: {error} (call applet with action=catalog for node shapes)")
    })
}

#[async_trait]
impl Tool for AppletTool {
    fn effect(&self, _input: &Value, _ctx: &ToolContext) -> jcode_tool_core::ToolEffect {
        jcode_tool_core::ToolEffect::External
    }

    fn name(&self) -> &str {
        "applet"
    }

    fn description(&self) -> &str {
        jcode_applet_types::express::TOOL_HINT
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "intent": super::intent_schema_property(),
                "action": {"type":"string","enum":["mount","update","patch","move","close","list","catalog"],"default":"mount"},
                "instance": {"type":"string"},
                "title": {"type":"string"},
                "view": {"type":"object"},
                "express": {"type":"string"},
                "state": {"type":"object"},
                "assets": {"type":"array","items":{"type":"object"}},
                "placement": {"anyOf":[{"type":"string"},{"type":"object"}]},
                "lifetime": {"type":"string","enum":["ephemeral","session","persistent"]},
                "ops": {"type":"array","items":{"type":"object"}},
                "base_revision": {"type":"integer"},
                "wait": {"type":"boolean","description":"Wait for the owner's action and state."},
                "timeout_seconds": {"type":"integer"}
            }
        })
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        let waiting = waits_for_action(self.name(), &input);
        if waiting
            && let Some((id, wait)) =
                crate::applets::owner_wait_for_call(&ctx.session_id, &ctx.tool_call_id)?
        {
            let shown_in = wait.shown_in.as_deref().unwrap_or(&ctx.session_id);
            let home = Home {
                shown_in,
                requester: &ctx.session_id,
            };
            let snapshot = crate::applets::snapshot_for_session(shown_in)?;
            let revision = snapshot.get(&id).map_or(0, |i| i.document.revision);
            publish(shown_in, snapshot);
            let remaining = wait
                .deadline_ms
                .saturating_sub(chrono::Utc::now().timestamp_millis());
            return owner_result(
                &ctx,
                home.local_id(&id),
                revision,
                Duration::from_millis(remaining.max(0) as u64),
            )
            .await;
        }
        let params: AppletInput = serde_json::from_value(input).context("invalid applet input")?;
        let action = params.action.as_deref().unwrap_or("mount");
        // The catalog is documentation: an agent can learn the syntax before a
        // Desktop is attached.
        if action == "catalog" {
            return Ok(ToolOutput::new(format!(
                "{}\n{}\n{}",
                self.description(),
                jcode_applet_types::express::catalog(),
                include_str!("applet_catalog.txt")
            ))
            .with_title("Native applet catalog"));
        }
        let target = super::interactive::applet_home(&ctx.session_id)
            .await
            .map_err(|error| {
                anyhow!("{error}; open this session in Jcode Desktop or reply in plain text")
            })?;
        let home = Home {
            shown_in: &target.shown_in,
            requester: &ctx.session_id,
        };
        let worker = target.worker.as_deref();
        if params.express.is_some() && !matches!(action, "mount" | "update") {
            bail!("express is only supported for mount and update");
        }
        if params.express.is_some() && params.view.is_some() {
            bail!("provide either view or express, not both");
        }
        let shown_in = home.shown_in;
        let wait_for_seconds = params
            .timeout_seconds
            .unwrap_or(OWNER_WAIT_MAX_SECONDS)
            .clamp(1, OWNER_WAIT_MAX_SECONDS);
        let wait = waiting.then(|| {
            OwnerWait::new(
                ctx.tool_call_id.clone(),
                chrono::Utc::now().timestamp_millis() + (wait_for_seconds * 1000) as i64,
            )
        });
        let require_id = || {
            params
                .instance
                .as_deref()
                .map(|id| home.shown_id(id))
                .ok_or_else(|| anyhow!("instance is required for {action}"))
        };

        let (snapshot, id) = match action {
            "list" => {
                let snapshot = crate::applets::snapshot_for_session(shown_in)?;
                let lines: Vec<String> = snapshot
                    .instances
                    .iter()
                    .filter(|i| {
                        snapshot
                            .requesters
                            .get(&i.id)
                            .map_or(shown_in, String::as_str)
                            == home.requester
                    })
                    .map(|i| {
                        format!(
                            "- `{}` rev {} \"{}\" state {}",
                            home.local_id(&i.id),
                            i.document.revision,
                            i.document.title,
                            cap(i.document.state.to_string(), 300)
                        )
                    })
                    .collect();
                let text = if lines.is_empty() {
                    "No applets mounted in this session.".to_string()
                } else {
                    lines.join("\n")
                };
                return Ok(ToolOutput::new(text).with_title("applet list"));
            }
            "mount" | "update" => {
                let existing = crate::applets::snapshot_for_session(shown_in)?;
                let id = match (&params.instance, action) {
                    (Some(id), _) => home.shown_id(id),
                    (None, "mount") => home.shown_id(&generate_instance_id(
                        params.title.as_deref().unwrap_or("applet"),
                    )),
                    _ => bail!("instance is required for update"),
                };
                let prior = existing.get(&id).filter(|_| {
                    existing
                        .requesters
                        .get(&id)
                        .map_or(shown_in, String::as_str)
                        == home.requester
                });
                if action == "update" && prior.is_none() {
                    bail!(
                        "no applet instance `{}` in this session; use mount",
                        home.local_id(&id)
                    );
                }
                let view = match (&params.view, &params.express) {
                    (Some(v), None) => parse_view(v.clone())?,
                    (None, Some(source)) => jcode_applet_types::compile_express(source)
                        .map_err(|error| anyhow!("invalid express: {error}"))?,
                    (None, None) => prior
                        .map(|p| p.document.view.clone())
                        .ok_or_else(|| anyhow!("view or express is required for mount"))?,
                    (Some(_), Some(_)) => unreachable!("rejected above"),
                };
                let title = match (&params.title, prior) {
                    (Some(title), _) => shown_title(worker, title.clone()),
                    (None, Some(prior)) => prior.document.title.clone(),
                    (None, None) => shown_title(worker, "Applet".to_string()),
                };
                let state = params
                    .state
                    .clone()
                    .or_else(|| prior.map(|p| p.document.state.clone()))
                    .unwrap_or_else(|| json!({}));
                let assets = params
                    .assets
                    .clone()
                    .or_else(|| prior.map(|p| p.document.assets.clone()))
                    .unwrap_or_default();
                let placement = match (&params.placement, prior) {
                    (None, Some(p)) => p.placement.clone(),
                    (raw, _) => resolve_placement(raw.as_ref(), &ctx, &home)?,
                };
                let lifetime = params
                    .lifetime
                    .or_else(|| prior.map(|p| p.lifetime))
                    .unwrap_or_default();
                let revision = prior.map(|p| p.document.revision + 1).unwrap_or(1);
                let snapshot = crate::applets::mount_waiting(
                    &home,
                    Instance {
                        id: id.clone(),
                        applet: agent::APPLET_ID.to_string(),
                        placement,
                        scope: Scope::Session {
                            session_id: shown_in.to_owned(),
                        },
                        lifetime,
                        document: Document {
                            revision,
                            title,
                            view,
                            state,
                            assets,
                        },
                    },
                    wait,
                )?;
                (snapshot, id)
            }
            "patch" => {
                let id = require_id()?;
                let ops = params
                    .ops
                    .clone()
                    .ok_or_else(|| anyhow!("ops is required for patch"))?;
                let (snapshot, _) =
                    crate::applets::patch(&home, &id, params.base_revision, &ops, wait)?;
                (snapshot, id)
            }
            "move" => {
                let id = require_id()?;
                let placement = resolve_placement(
                    Some(
                        params
                            .placement
                            .as_ref()
                            .ok_or_else(|| anyhow!("placement is required for move"))?,
                    ),
                    &ctx,
                    &home,
                )?;
                (
                    crate::applets::move_instance(&home, &id, placement, wait)?,
                    id,
                )
            }
            "close" => {
                let id = require_id()?;
                let (snapshot, existed) = crate::applets::close_home(&home, &id)?;
                let local = home.local_id(&id);
                if !existed {
                    bail!("no applet instance `{local}` in this session");
                }
                publish(shown_in, snapshot);
                wake_owner_waits();
                return Ok(
                    ToolOutput::new(format!("Closed applet `{local}`.")).with_title("applet")
                );
            }
            other => bail!("unknown applet action {other:?}"),
        };

        let revision = snapshot
            .get(&id)
            .map(|i| i.document.revision)
            .unwrap_or_default();
        let local = home.local_id(&id);

        publish(shown_in, snapshot);
        if !waiting {
            let shown = if home.is_forwarded() {
                format!(" Shown to the owner in session {shown_in}.")
            } else {
                String::new()
            };
            return Ok(ToolOutput::new(format!(
                "Applet `{local}` revision {revision}.{shown} User actions with custom names arrive as `[applet action]` messages; pass wait=true to block for one."
            ))
            .with_title("applet"));
        }
        owner_result(&ctx, local, revision, Duration::from_secs(wait_for_seconds)).await
    }
}

#[cfg(test)]
#[path = "applet_tests.rs"]
mod tests;
