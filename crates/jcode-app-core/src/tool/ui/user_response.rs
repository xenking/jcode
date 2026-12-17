//! User-facing Markdown responses rendered inline by Desktop from tool input.
use super::{Tool, ToolContext, ToolOutput};
use crate::message::ToolCall;
use anyhow::Result;
use async_trait::async_trait;
use jcode_session_types::assistant_text::USER_RESPONSE_SHOWN as SHOWN;
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) use jcode_session_types::assistant_text::USER_RESPONSE_TOOL as NAME;

/// The Markdown a round answered with when it ends the turn: `calls` is one
/// `user_response` call and `output` is its receipt. A mixed round, a failed
/// call or a disconnected Desktop (whose result asks for a plain reply) keep
/// the loop going.
pub(crate) fn round_answer<'a>(calls: &'a [ToolCall], output: &ToolOutput) -> Option<&'a str> {
    let [call] = calls else {
        return None;
    };
    (call.name == NAME && output.output == SHOWN)
        .then(|| call.input.get("content")?.as_str())
        .flatten()
}

pub(super) struct UserResponseTool;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    content: String,
    title: Option<String>,
    #[serde(rename = "intent")]
    _intent: Option<String>,
    #[serde(rename = "accept_large_output")]
    _accept_large_output: Option<bool>,
}

#[async_trait]
impl Tool for UserResponseTool {
    fn effect(&self, _input: &Value, _ctx: &ToolContext) -> jcode_tool_core::ToolEffect {
        jcode_tool_core::ToolEffect::External
    }

    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        "Reply in Desktop Markdown. Do not duplicate as assistant text."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "content": {"type": "string", "description": "Response Markdown."},
                "title": {"type": "string"},
                "intent": super::intent_schema_property()
            },
            "required": ["content"]
        })
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        let input: Input = serde_json::from_value(input)?;
        let mut output = if super::interactive::has_user_response_client(&ctx.session_id) {
            ToolOutput::new(SHOWN)
        } else {
            ToolOutput::new(format!(
                "Desktop is disconnected. Send this Markdown as your normal assistant reply instead:\n\n{}",
                input.content
            ))
        };
        output.title = input.title;
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> ToolContext {
        ToolContext {
            session_id: "user-response-test".into(),
            message_id: "msg".into(),
            tool_call_id: "call".into(),
            working_dir: None,
            stdin_request_tx: None,
            graceful_shutdown_signal: None,
            execution_mode: crate::tool::ToolExecutionMode::AgentTurn,
        }
    }

    #[tokio::test]
    async fn user_response_acknowledges_without_echoing_the_markdown() {
        let _desktop = crate::tool::interactive::attach_desktop(&context().session_id);
        let mut outputs = Vec::new();
        for title in [None, Some("Summary")] {
            let content = "# Answer\n\n**Markdown** with Unicode: 日本語\n";
            let result = UserResponseTool
                .execute(
                    json!({
                        "content": content, "title": title,
                        "intent": "Respond", "accept_large_output": null
                    }),
                    context(),
                )
                .await
                .unwrap();
            // Desktop renders the call's input. The model needs only a receipt.
            assert!(!result.output.is_empty());
            assert!(!result.output.contains("**Markdown**"), "{}", result.output);
            assert_eq!(result.title.as_deref(), title);
            assert!(result.metadata.is_none());
            assert!(result.images.is_empty());
            outputs.push(result.output);
        }
        let result = UserResponseTool
            .execute(json!({"content": ""}), context())
            .await
            .unwrap();
        outputs.push(result.output);
        assert!(result.title.is_none());
        outputs.dedup();
        assert_eq!(outputs.len(), 1, "the receipt is fixed: {outputs:?}");
    }

    #[tokio::test]
    async fn user_response_without_desktop_preserves_the_markdown_for_a_plain_reply() {
        let mut ctx = context();
        ctx.session_id.push_str("-disconnected");
        let result = UserResponseTool
            .execute(json!({"content": "# Reply", "title": "Summary"}), ctx)
            .await
            .unwrap();
        assert!(result.output.contains("# Reply"));
        assert!(result.output.contains("assistant"));
        assert_eq!(result.title.as_deref(), Some("Summary"));
    }

    #[tokio::test]
    async fn user_response_rejects_invalid_input() {
        // Use a distinct session so other tests cannot grant this call access.
        let mut ctx = context();
        ctx.session_id.push_str("-invalid");
        let _desktop = crate::tool::interactive::attach_desktop(&ctx.session_id);
        for input in [
            json!({}),
            json!({"content": null}),
            json!({"content": 42}),
            json!({"content": "ok", "title": 42}),
            json!({"content": "ok", "unexpected": true}),
        ] {
            assert!(UserResponseTool.execute(input, ctx.clone()).await.is_err());
        }
    }

    #[test]
    fn user_response_builtin_schema() {
        let registry = crate::tool::Registry::empty();
        let mut base = crate::tool::Registry::base_tools(&registry.skills);
        let def = base.remove("user_response").unwrap().to_definition();
        assert_eq!(def.input_schema["required"], json!(["content", "intent"]));
        assert_eq!(def.input_schema["additionalProperties"], false);
        assert!(def.description.contains("Do not duplicate"));
    }
}
