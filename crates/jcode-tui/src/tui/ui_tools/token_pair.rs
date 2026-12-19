use super::ToolCall;
use unicode_width::UnicodeWidthStr;

pub(in crate::tui) fn tool_token_pair(tool: &ToolCall, result: &str) -> (usize, usize) {
    use crate::message::{ContentBlock, Role, TokenFamily};
    let family = TokenFamily::default();
    let call = ContentBlock::ToolUse {
        id: String::new(),
        name: tool.name.clone(),
        input: tool.input.clone(),
        thought_signature: None,
    };
    let (_, arguments) =
        crate::compaction::conversation_block_tokens(family, Role::Assistant, &call, false);
    (arguments, crate::message::estimate_text(family, result))
}

/// `args+result tok`: both charges in the width of one badge.
pub(in crate::tui) fn tool_token_pair_label(arguments: usize, result: usize) -> String {
    let args = crate::util::format_approx_token_count(arguments);
    format!(
        "{}+{}",
        args.trim_end_matches(" tok"),
        crate::util::format_approx_token_count(result)
    )
}

/// The paired usage label, or the result alone when the pair would push the
/// tool name (`name_width` cells) off a row of `row_width` cells.
pub(in crate::tui) fn fitted_tool_usage_label(
    (arguments, result): (usize, usize),
    name_width: usize,
    row_width: usize,
    usage: impl Fn(&str) -> String,
) -> String {
    let pair = usage(&tool_token_pair_label(arguments, result));
    if name_width + " · ".width() + pair.width() <= row_width {
        pair
    } else {
        usage(&crate::util::format_approx_token_count(result))
    }
}

/// Label and severity color for a batch subcall row that starts with `prefix`.
pub(super) fn subcall_token_badge(
    tool: &ToolCall,
    content: &str,
    prefix: &str,
    max_width: Option<usize>,
) -> (String, ratatui::style::Color) {
    let (arguments, result) = tool_token_pair(tool, content);
    let color = match crate::util::approx_tool_output_token_severity(arguments.max(result)) {
        crate::util::ApproxTokenSeverity::Normal => super::rgb(118, 118, 118),
        crate::util::ApproxTokenSeverity::Warning => super::rgb(214, 184, 92),
        crate::util::ApproxTokenSeverity::Danger => super::rgb(224, 118, 118),
    };
    let pair = tool_token_pair_label(arguments, result);
    let label = if max_width.is_some_and(|width| {
        prefix.width() + " · ".width() + super::tool_usage_label(&pair, None, content).width()
            > width
    }) {
        crate::util::format_approx_token_count(result)
    } else {
        pair
    };
    (label, color)
}
