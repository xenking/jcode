use super::ToolCall;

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

pub(in crate::tui) fn tool_token_pair_label(arguments: usize, result: usize) -> String {
    let args = crate::util::format_approx_token_count(arguments);
    let result = crate::util::format_approx_token_count(result);
    format!(
        "{}/{} args/result",
        args.trim_end_matches(" tok"),
        result.trim_end_matches(" tok")
    )
}
