//! The ordinary overflow guard still runs after any optional presentation step.
use super::{Registry, ToolOutput, codemode_ledger, result_artifact};
use anyhow::Result;
use serde_json::Value;

impl Registry {
    /// Maximum fraction of context budget a single tool output may occupy.
    /// Even if we have room, a single output shouldn't dominate the context.
    const SINGLE_OUTPUT_MAX_FRACTION: f32 = 0.30;

    const CONTEXT_GUARD_THRESHOLD: f32 = 0.90;

    pub(super) async fn max_tool_output_bytes(&self, nested: bool) -> usize {
        if nested {
            return result_artifact::INLINE_BYTES;
        }
        let compaction = self.compaction.read().await;
        let budget = compaction.token_budget();
        if budget == 0 {
            return result_artifact::INLINE_BYTES;
        }
        let remaining = ((budget as f32 * Self::CONTEXT_GUARD_THRESHOLD) as usize)
            .saturating_sub(compaction.effective_token_count());
        let max_tokens = remaining.min((budget as f32 * Self::SINGLE_OUTPUT_MAX_FRACTION) as usize);
        compaction
            .token_family()
            .bytes_for_tokens(max_tokens)
            .min(result_artifact::INLINE_BYTES)
    }

    pub(super) async fn guard_context_overflow(
        &self,
        session: &str,
        mut output: ToolOutput,
        nested: bool,
    ) -> Result<ToolOutput> {
        let max_bytes = self.max_tool_output_bytes(nested).await;
        let structured = output.structured.as_ref().map(Value::to_string);
        if output.output.len() <= max_bytes
            && structured
                .as_ref()
                .is_none_or(|value| value.len() <= max_bytes)
        {
            return Ok(output);
        }
        let text = if output.output.len() > max_bytes
            && (!nested
                || structured
                    .as_ref()
                    .is_none_or(|value| value.len() <= max_bytes))
        {
            output.output.as_str()
        } else {
            structured.as_deref().unwrap_or(&output.output)
        };
        let parsed = match serde_json::from_str::<Value>(text) {
            Ok(parsed) => Some(parsed),
            Err(error) => {
                crate::logging::debug(&format!(
                    "Storing tool output as a plain-text artifact: {error}"
                ));
                None
            }
        };
        let descriptor = match result_artifact::save(session, text, parsed.as_ref()) {
            Ok(descriptor) => descriptor,
            Err(error) if nested => {
                crate::logging::warn(&format!("Cannot store nested tool result: {error:#}"));
                return Ok(output);
            }
            Err(error) => {
                return Err(error.context("tool ran; do not retry just to recover the result"));
            }
        };
        if nested {
            let metadata = output.metadata.get_or_insert_with(|| serde_json::json!({}));
            if let Some(fields) = metadata.as_object_mut() {
                fields.insert("result_artifact".into(), descriptor);
            }
        } else {
            output.output = result_artifact::render(&descriptor, max_bytes);
            output.structured = Some(descriptor);
            codemode_ledger::clear_report_boundary(&mut output.metadata);
        }
        Ok(output)
    }
}
