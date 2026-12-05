//! `ask`: block the turn on the user answering 1-4 multiple-choice questions.
//!
//! The question goes through [`super::interactive::ask`]: it is shown on the
//! nearest client up the session's spawn chain and stays pending, with no
//! timeout and no assumed answer, until a client attaches and a person replies.
use super::{Tool, ToolContext, ToolOutput};
use crate::protocol::{AskKind, AskQuestion, AskRecord, validate_ask_questions};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use jcode_applet_types::{Document, Limits, NodeKind, View};
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) struct AskTool;

/// Where the typed record rides on the tool output until it is stored.
const METADATA_KEY: &str = "ask_record";

/// The typed record an `ask` call attached to its output, if `name` is `ask`.
pub(crate) fn output_record(name: &str, output: &ToolOutput) -> Option<Box<AskRecord>> {
    if !jcode_session_types::is_ask_tool(name) {
        return None;
    }
    serde_json::from_value(output.metadata.as_ref()?.get(METADATA_KEY)?.clone())
        .ok()
        .map(Box::new)
}

#[derive(Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
enum Action {
    #[default]
    Ask,
    Open,
    Wait,
    Update,
    Withdraw,
    List,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    view: Option<View>,
    express: Option<String>,
}

/// Compile and validate a card body exactly as the `ask` tool does, for asks
/// that attached clients open.
pub(crate) fn compile_body(body: crate::protocol::AskBody) -> Result<Box<View>> {
    Body {
        view: body.view,
        express: body.express,
    }
    .compile()
}

impl Body {
    fn compile(self) -> Result<Box<View>> {
        let view = match (self.view, self.express) {
            (Some(view), None) => view,
            (None, Some(source)) => {
                jcode_applet_types::compile_express(&source).map_err(|e| anyhow!(e))?
            }
            _ => anyhow::bail!("ask body requires exactly one of view or express"),
        };
        let document = Document {
            revision: 0,
            title: String::new(),
            view,
            state: json!({}),
            assets: vec![],
        };
        let mut manifest = jcode_applet_types::agent::manifest();
        manifest.capabilities.clear();
        jcode_applet_types::validate_document(&document, &manifest, &Limits::default())?;
        fn valid_body(node: &View) -> bool {
            node.actions().is_empty()
                && !matches!(node.kind, NodeKind::Tabs { .. } | NodeKind::Html { .. })
                && (!matches!(
                    node.kind,
                    NodeKind::Input { .. } | NodeKind::Toggle { .. } | NodeKind::Select { .. }
                ) || node.field.is_some())
                && node.children().into_iter().all(valid_body)
        }
        anyhow::ensure!(
            valid_body(&document.view),
            "ask body may contain presentation and labeled form widgets, but no actions, tabs, or HTML"
        );
        jcode_applet_types::form::fields(&document.view)?;
        Ok(Box::new(document.view))
    }
}

#[derive(Deserialize)]
struct Input {
    #[serde(default)]
    action: Action,
    questions: Option<Vec<AskQuestion>>,
    body: Option<Body>,
    #[serde(default)]
    clear_body: bool,
    request_id: Option<String>,
    reason: Option<String>,
}

#[async_trait]
impl Tool for AskTool {
    fn effect(&self, _input: &Value, _ctx: &ToolContext) -> jcode_tool_core::ToolEffect {
        jcode_tool_core::ToolEffect::External
    }

    fn name(&self) -> &str {
        jcode_session_types::ASK_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Ask the user to fill a native form or answer 1-4 multiple-choice questions, blocking until they submit or decline. For a genuine \
         owner decision you cannot research, instead of a free-text question; never for facts you \
         can look up. Batch pending decisions into one call and label your recommended option \
         \"(Recommended)\". The user may skip questions; do not treat a skip as a selection. \
         A swarm worker's question is shown to the user attached to its spawner or the swarm root; \
         it waits, however long that takes, and is never answered for the user. Use action=open to \
         show the card and continue work. A reply wakes you or arrives at the next turn boundary, and wait can still retrieve it using the request_id. \
         Use update to replace questions or the native body, withdraw with a user-visible reason, \
         or list to find your pending cards. Form controls return a JSON object keyed by bind ID; omit questions when using form controls. \
         Approval identity, arguments and choices cannot be edited. After adding optional approval context fields, use wait to read the submitted values."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "action": {"enum": ["ask", "open", "wait", "update", "withdraw", "list"], "default": "ask"},
                "request_id": {"type": "string"},
                "reason": {"type": "string", "description": "User-visible reason for withdrawal."},
                "clear_body": {"type": "boolean", "description": "Remove the native layout on update."},
                "body": {
                    "type": "object", "additionalProperties": false,
                    "description": "Native layout. Supply view or express, not both. Use it alone for a form, or beside questions for context.",
                    "properties": {
                        "express": {"type": "string", "description": "Example: root = Form([{\"type\":\"input\",\"bind\":\"name\",\"field\":{\"label\":\"Name\",\"required\":true}}]). Form takes a JSON array of native View nodes; Markdown(text) is context only."},
                        "view": {"type": "object", "description": "Applet View tree (stack, grid, markdown, table, etc). For fields use type=input (multiline:true for a textarea), toggle, or select (options:[{label,value}]). Set bind to a unique ID and field:{label,required?,default?,mode?,min?,max?,min_length?,max_length?}. Input mode:number gives a number. Select defaults to single choice; mode:multiple gives a list and mode:dropdown gives one choice. Toggle gives a boolean. No actions in the body."}
                    }
                },
                "questions": {
                    "type": "array", "minItems": 1, "maxItems": 4,
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "question": {"type": "string", "description": "Full question, ending with '?'."},
                            "header": {"type": "string", "description": "Short label, max ~12 chars."},
                            "options": {
                                "type": "array", "minItems": 2, "maxItems": 6,
                                "items": {
                                    "type": "object",
                                    "additionalProperties": false,
                                    "properties": {
                                        "label": {"type": "string"},
                                        "description": {"type": "string"}
                                    },
                                    "required": ["label"]
                                }
                            },
                            "multi_select": {"type": "boolean"},
                            "allow_other": {"type": "boolean", "description": "Offer a free-text Other answer."}
                        },
                        "required": ["question", "options"]
                    }
                },
                "intent": super::intent_schema_property()
            }
        })
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        let input: Input = serde_json::from_value(input)?;
        if let Some(questions) = &input.questions {
            validate_ask_questions(questions).map_err(|e| anyhow!(e))?;
            anyhow::ensure!(
                questions.iter().all(|q| q.approval.is_none()),
                "ask questions cannot carry a tool approval"
            );
        }
        let require_id = || {
            input
                .request_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| anyhow!("request_id is required"))
        };
        let body = input.body.map(Body::compile).transpose()?;
        match input.action {
            Action::Wait => {
                return Ok(answered_output(
                    super::interactive::wait(
                        &ctx.session_id,
                        &ctx.tool_call_id,
                        require_id()?.to_owned(),
                    )
                    .await?,
                ));
            }
            Action::Withdraw => {
                let reason = input.reason.as_deref().map(str::trim).unwrap_or("");
                anyhow::ensure!(
                    !reason.is_empty() && reason.len() <= 1000,
                    "withdraw needs a reason of 1 to 1000 bytes"
                );
                super::interactive::withdraw_ask(
                    &ctx.session_id,
                    require_id()?,
                    reason.to_owned(),
                )?;
                return Ok(ToolOutput::new("Ask withdrawn."));
            }
            Action::Update => {
                anyhow::ensure!(
                    !input.clear_body || body.is_none(),
                    "use body or clear_body, not both"
                );
                anyhow::ensure!(
                    input.questions.is_some() || body.is_some() || input.clear_body,
                    "update needs questions, body, or clear_body"
                );
                let id = require_id()?;
                let body = if input.clear_body {
                    Some(None)
                } else {
                    body.map(Some)
                };
                let revision =
                    super::interactive::update(&ctx.session_id, id, input.questions, body)?;
                return Ok(ToolOutput::new(
                    json!({"request_id":id,"revision":revision}).to_string(),
                ));
            }
            Action::List => {
                let asks = super::interactive::owned_pending(&ctx.session_id).into_iter()
                    .map(|(id, kind, revision)| json!({"request_id": id, "kind": kind, "revision": revision})).collect::<Vec<_>>();
                return Ok(ToolOutput::new(json!({"pending":asks}).to_string()));
            }
            Action::Ask | Action::Open => {}
        }
        let request = super::interactive::AskRequest {
            requester: ctx.session_id.clone(),
            call: ctx.tool_call_id.clone(),
            questions: input.questions.unwrap_or_default(),
            kind: AskKind::Question,
            chain: None,
            direct: ctx.stdin_request_tx.clone(),
            attach_wait: None,
            parks_turn: true,
        };
        if input.action == Action::Open {
            let request_id = super::interactive::open(request, body).await?;
            return Ok(ToolOutput::new(
                json!({"request_id":request_id,"revision":0}).to_string(),
            ));
        }
        Ok(answered_output(
            super::interactive::ask_with_body(request, body).await?,
        ))
    }
}

fn answered_output(ask: super::interactive::AnsweredAsk) -> ToolOutput {
    let response = ask.response;
    let record = AskRecord::new(ask.questions, response.clone());
    let declined = record.declined();
    let mut output =
        ToolOutput::new(record.model_text()).with_metadata(json!({ METADATA_KEY: record }));
    if let Some(answers) = response.answers {
        for (question_index, answer) in answers.into_iter().enumerate() {
            for (index, (media_type, data)) in answer.other_images.into_iter().enumerate() {
                output = output.with_labeled_image(
                    media_type,
                    data,
                    format!(
                        "Question {} free answer, image {}",
                        question_index + 1,
                        index + 1
                    ),
                );
            }
            for (option, images) in answer.comment_images {
                for (index, (media_type, data)) in images.into_iter().enumerate() {
                    output = output.with_labeled_image(
                        media_type,
                        data,
                        format!(
                            "Question {} option {:?} comment, image {}",
                            question_index + 1,
                            option,
                            index + 1
                        ),
                    );
                }
            }
        }
    }
    output.title = Some(if declined {
        "User declined".into()
    } else {
        "User answered".into()
    });
    output
}

#[cfg(test)]
#[path = "ask_tests.rs"]
mod tests;
