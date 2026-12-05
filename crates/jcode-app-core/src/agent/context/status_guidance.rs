//! Repeated status guidance in tool results.
//!
//! A later result that repeats a guidance paragraph the model can still see
//! stores a short pointer instead. Compaction can later fold the result that
//! held the full paragraph, so the request projection expands the first
//! surviving pointer whenever no full copy precedes it. The decision at write
//! time saves context. The projection keeps it safe across compaction.

use super::*;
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
        let Some((start, end)) = paragraph_range(text, guidance.paragraph) else {
            return;
        };
        let active_start = self.session.compaction().map_or(0, |c| c.compacted_count);
        let already_visible = self
            .session
            .iter_messages_from(active_start)
            .flat_map(|message| message.content.iter())
            .any(|block| {
                successful_result(block)
                    .is_some_and(|content| paragraph_range(content, guidance.paragraph).is_some())
            });
        if already_visible {
            text.replace_range(start..end, &format!("\n\n{}", guidance.pointer));
        }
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
                    let content = successful_result(item)?;
                    if paragraph_range(content, guidance.paragraph).is_some() {
                        Some(None)
                    } else {
                        paragraph_range(content, guidance.pointer).map(|_| Some((index, block)))
                    }
                })
        });
        let Some(Some((index, block))) = first else {
            continue;
        };
        if let ContentBlock::ToolResult { content, .. } = &mut messages[index].content[block]
            && let Some((start, end)) = paragraph_range(content, guidance.pointer)
        {
            content.replace_range(start..end, &format!("\n\n{}", guidance.paragraph));
        }
    }
    messages
}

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

#[cfg(test)]
#[path = "status_guidance_tests.rs"]
mod tests;
