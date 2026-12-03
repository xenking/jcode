use std::collections::HashSet;

use super::name_policy::is_mcp_tool_name;
use super::{Registry, session_tool_policy, tool_name_is_allowed, tool_name_is_disabled};

impl Registry {
    pub(super) fn mcp_dispatch_is_allowed(
        &self,
        session: &str,
        server: &str,
        raw: &str,
        alias: &str,
        surface: &str,
    ) -> bool {
        let Some(policy) = session_tool_policy(session) else {
            return true;
        };
        let mut names = self.mcp_policy_names(server, raw);
        names.insert(alias.to_string());
        policy.allowed_tools.as_ref().is_none_or(|allowed| {
            (!policy.grant_locked && allowed.contains(surface))
                || names.iter().any(|name| tool_name_is_allowed(allowed, name))
        }) && !names
            .iter()
            .any(|name| tool_name_is_disabled(&policy.disabled_tools, name))
    }
}

/// Whether an allowlist selector includes another selector, not whether the
/// model may see an MCP discovery or dispatch wrapper.
pub(crate) fn tool_selector_covers(selector: &str, target: &str) -> bool {
    selector == target
        || (selector == "mcp" && is_mcp_tool_name(target))
        || (selector
            .strip_prefix("mcp__")
            .is_some_and(|server| !server.is_empty() && !server.contains("__"))
            && target
                .strip_prefix(selector)
                .is_some_and(|rest| rest.starts_with("__")))
}

pub(crate) fn intersect_tool_allowlists(
    left: Option<&HashSet<String>>,
    right: Option<&HashSet<String>>,
) -> Option<HashSet<String>> {
    match (left, right) {
        (Some(left), Some(right)) => Some(
            left.iter()
                .filter(|name| {
                    right
                        .iter()
                        .any(|selector| tool_selector_covers(selector, name))
                })
                .chain(right.iter().filter(|name| {
                    left.iter()
                        .any(|selector| tool_selector_covers(selector, name))
                }))
                .cloned()
                .collect(),
        ),
        (left, right) => left.or(right).cloned(),
    }
}

pub(crate) fn can_delegate_tool(selection: &crate::config::ToolSelection, tool: &str) -> bool {
    selection.allowed_tools.as_ref().is_none_or(|allowed| {
        allowed
            .iter()
            .any(|selector| tool_selector_covers(selector, tool))
    }) && !selection
        .disabled_tools
        .iter()
        .any(|denied| tool_selector_covers(denied, tool))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_grant_tool_selectors_do_not_confuse_a_wrapper_with_authority() {
        let selection = crate::config::ToolSelection {
            allowed_tools: Some(["mcp__files".into(), "mcp_call".into()].into()),
            disabled_tools: ["mcp__files__write".into()].into(),
        };
        assert!(can_delegate_tool(&selection, "mcp__files__read"));
        assert!(!can_delegate_tool(&selection, "mcp__files__write"));
        assert!(!can_delegate_tool(&selection, "mcp__files_other__read"));
        assert!(!can_delegate_tool(&selection, "mcp__slack__post"));
        assert!(!can_delegate_tool(&selection, "mcp"));
        assert_eq!(
            intersect_tool_allowlists(
                selection.allowed_tools.as_ref(),
                Some(&["mcp__files__read".into(), "mcp__slack__post".into()].into()),
            ),
            Some(["mcp__files__read".into()].into())
        );
    }
}
