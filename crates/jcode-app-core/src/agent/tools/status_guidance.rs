//! Repeated status guidance in tool results.
//!
//! A later result that repeats a guidance paragraph the model can still see
//! stores a short pointer instead. Compaction can later fold the result that
//! held the full paragraph, so the request projection expands the first
//! surviving pointer whenever no full copy precedes it. The decision at write
//! time saves context. The projection keeps it safe across compaction.

use crate::agent::Agent;
use crate::message::{ContentBlock, Message};
use crate::tool::ToolOutput;

/// A guidance paragraph and the pointer that replaces later copies.
struct Guidance {
    paragraph: &'static str,
    pointer: &'static str,
}

const BACKGROUND: Guidance = Guidance {
    paragraph: crate::tool::BACKGROUND_WAIT_GUIDANCE,
    pointer: "(Same background-task guidance as above.)",
};

const TODO: Guidance = Guidance {
    paragraph: crate::tool::todo::output::TODO_COMPACT_GUIDANCE,
    pointer: "(Descriptions omitted as above.)",
};

const ALL: [Guidance; 2] = [BACKGROUND, TODO];

impl Guidance {
    fn successful_result(block: &ContentBlock) -> Option<&str> {
        match block {
            ContentBlock::ToolResult {
                content, is_error, ..
            } if *is_error != Some(true) => Some(content),
            _ => None,
        }
    }

    /// The last occurrence of `paragraph` as a whole paragraph, with the blank
    /// line before it.
    fn paragraph_range(text: &str, paragraph: &str) -> Option<(usize, usize)> {
        let (start, _) = text.rmatch_indices(paragraph).find(|(start, _)| {
            let end = start + paragraph.len();
            text[..*start].ends_with('\n') && (end == text.len() || text[end..].starts_with('\n'))
        })?;
        Some((
            text[..start].trim_end_matches('\n').len(),
            start + paragraph.len(),
        ))
    }
}

impl Agent {
    pub(in crate::agent) fn shape_tool_output_for_history(
        &self,
        name: &str,
        mut result: ToolOutput,
    ) -> ToolOutput {
        self.dedup_tool_status_guidance(name, &mut result);
        super::tools::cap_tool_output_for_history(name, result)
    }

    /// Only native status wrappers qualify, never arbitrary command output.
    pub(in crate::agent) fn dedup_tool_status_guidance(&self, name: &str, result: &mut ToolOutput) {
        let metadata = result.metadata.as_ref();
        if metadata.is_some_and(|m| m["background"] == true)
            || (name == "swarm"
                && (result.output.contains("\n\n(You can keep working; this wait runs in the background.)\n\n")
                    || result.output.contains("\n\n(Blocking member waits are no longer supported; this wait was started asynchronously.)\n\n")))
        {
            self.dedup_status_paragraph(&mut result.output, &BACKGROUND);
        } else if name == "todo" && metadata.is_some_and(|m| m["todos"].is_array()) {
            self.dedup_status_paragraph(&mut result.output, &TODO);
        }
    }

    pub(in crate::agent) fn dedup_background_guidance(&self, text: &mut String) {
        self.dedup_status_paragraph(text, &BACKGROUND);
    }

    fn dedup_status_paragraph(&self, text: &mut String, guidance: &Guidance) {
        let Some((start, end)) = Guidance::paragraph_range(text, guidance.paragraph) else {
            return;
        };
        let active_start = self.session.compaction().map_or(0, |c| c.compacted_count);
        let already_visible = self
            .session
            .iter_messages_from(active_start)
            .flat_map(|message| message.content.iter())
            .any(|block| {
                Guidance::successful_result(block).is_some_and(|content| {
                    Guidance::paragraph_range(content, guidance.paragraph).is_some()
                })
            });
        if already_visible {
            text.replace_range(start..end, &format!("\n\n{}", guidance.pointer));
        }
    }

    /// Give back each guidance paragraph whose every full copy was folded away,
    /// at the first pointer still in the request. Messages that already hold the
    /// first full copy, or no pointer, are left untouched.
    pub(in crate::agent) fn restore_folded_guidance(mut messages: Vec<Message>) -> Vec<Message> {
        for guidance in &ALL {
            let first = messages.iter().enumerate().find_map(|(index, message)| {
                message
                    .content
                    .iter()
                    .enumerate()
                    .find_map(|(block, item)| {
                        let content = Guidance::successful_result(item)?;
                        if Guidance::paragraph_range(content, guidance.paragraph).is_some() {
                            Some(None)
                        } else {
                            Guidance::paragraph_range(content, guidance.pointer)
                                .map(|_| Some((index, block)))
                        }
                    })
            });
            let Some(Some((index, block))) = first else {
                continue;
            };
            if let ContentBlock::ToolResult { content, .. } = &mut messages[index].content[block]
                && let Some((start, end)) = Guidance::paragraph_range(content, guidance.pointer)
            {
                content.replace_range(start..end, &format!("\n\n{}", guidance.paragraph));
            }
        }
        messages
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Role;
    use crate::tool::Registry;
    use std::sync::Arc;

    struct NoNetworkProvider;

    #[async_trait::async_trait]
    impl crate::provider::Provider for NoNetworkProvider {
        async fn complete(
            &self,
            _: &[crate::message::Message],
            _: &[crate::message::ToolDefinition],
            _: &str,
            _: Option<&str>,
        ) -> anyhow::Result<crate::provider::EventStream> {
            anyhow::bail!("test must not call provider")
        }

        fn name(&self) -> &str {
            "mock"
        }

        fn fork(&self) -> Arc<dyn crate::provider::Provider> {
            Arc::new(Self)
        }
    }

    fn result(id: &str, content: &str, is_error: Option<bool>) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: id.into(),
                content: content.into(),
                is_error,
            }]
            .into(),
            timestamp: None,
            tool_duration_ms: None,
        }
    }

    fn texts(messages: &[Message]) -> Vec<&str> {
        messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn later_copies_point_at_the_first_unchanged_tool_guidance() {
        let _lock = crate::storage::lock_test_env();
        let mut agent = Agent::new_provisional_with_initial_working_dir(
            Arc::new(NoNetworkProvider),
            Registry::empty(),
            None,
        );
        let guidance = BACKGROUND.paragraph;
        let first =
            format!("Tool 'bash' was moved to background by the user (task_id: 1).\n\n{guidance}");
        let later =
            format!("Tool 'bash' was moved to background by the user (task_id: 2).\n\n{guidance}");
        for (index, mut content, is_error) in [
            (0, first.clone(), None),
            (1, later.clone(), None),
            (2, later.clone(), Some(true)),
        ] {
            if is_error.is_none() {
                let mut output =
                    ToolOutput::new(content).with_metadata(serde_json::json!({"background": true}));
                agent.dedup_tool_status_guidance("bash", &mut output);
                content = output.output;
            }
            agent.add_tool_result(
                vec![ContentBlock::ToolResult {
                    tool_use_id: format!("call_{index}"),
                    content,
                    is_error,
                }],
                10,
                None,
                None,
                None,
                None,
            );
        }
        let messages = agent.session.provider_messages();
        let pointed = format!(
            "Tool 'bash' was moved to background by the user (task_id: 2).\n\n{}",
            BACKGROUND.pointer
        );
        assert_eq!(
            texts(messages),
            [first.as_str(), pointed.as_str(), later.as_str()]
        );
        let mut command_stdout = ToolOutput::new(later.clone());
        agent.dedup_tool_status_guidance("bash", &mut command_stdout);
        assert_eq!(command_stdout.output, later);
    }

    #[test]
    fn projection_restores_only_the_first_pointer_without_a_full_copy() {
        for guidance in &ALL {
            let full = format!("status one\n\n{}", guidance.paragraph);
            let pointer = format!("status two\n\n{}", guidance.pointer);
            let failed = format!("failed\n\n{}", guidance.paragraph);

            let kept = vec![result("a", &full, None), result("b", &pointer, None)];
            let kept = Agent::restore_folded_guidance(kept);
            assert_eq!(texts(&kept), [full.as_str(), pointer.as_str()]);

            // An error result does not count as the visible copy.
            let folded = vec![
                result("e", &failed, Some(true)),
                result("b", &pointer, None),
                result("c", &pointer, None),
            ];
            let folded = Agent::restore_folded_guidance(folded);
            let restored = format!("status two\n\n{}", guidance.paragraph);
            assert_eq!(
                texts(&folded),
                [failed.as_str(), restored.as_str(), pointer.as_str()]
            );
        }
    }
}
