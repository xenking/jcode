use jcode_session_types::SpawnGrant;
use std::collections::HashSet;

use crate::config::ToolSelection;
use crate::session::Session;

pub(super) fn spawner_tool_selection(session_id: &str) -> ToolSelection {
    if let Some(selection) = crate::tool::session_delegable_tool_selection(session_id) {
        return selection;
    }
    let base = crate::config::config().tools.selection();
    let saved = Session::load_startup_stub(session_id);
    let (profile, modes, grant) = match &saved {
        Ok(session) => (
            session.agent_profile(),
            session.pinned_skill_names(),
            session.spawn_grant(),
        ),
        Err(error) if !crate::session::session_exists(session_id) => {
            let _ = error;
            (None, &[][..], None)
        }
        Err(error) => {
            crate::logging::warn(&format!(
                "cannot recover tool authority for {session_id}: {error}"
            ));
            return ToolSelection {
                allowed_tools: Some(HashSet::new()),
                disabled_tools: HashSet::new(),
            };
        }
    };
    let (allowed_tools, disabled_tools) = crate::agent::effective_tool_selection(
        &(base.allowed_tools, base.disabled_tools),
        profile,
        modes,
        grant,
    );
    ToolSelection {
        allowed_tools,
        disabled_tools,
    }
}

pub(super) fn normalize_selectors(selectors: &mut [String]) {
    for name in selectors {
        let trimmed = name.trim();
        let unqualified = trimmed.strip_prefix("functions.").unwrap_or(trimmed);
        let canonical = jcode_tool_types::resolve_tool_name(unqualified);
        if canonical != name.as_str() {
            *name = canonical.to_owned();
        }
    }
}

pub(super) fn freeze_selection(grant: &mut SpawnGrant, parent: ToolSelection) {
    let requested = grant
        .tools
        .as_ref()
        .map(|names| names.iter().cloned().collect());
    let mut allowed =
        crate::tool::intersect_tool_allowlists(parent.allowed_tools.as_ref(), requested.as_ref());
    let mut disabled = parent.disabled_tools;
    disabled.extend(grant.exclude_tools.drain(..));
    if let Some(name) = grant.profile.as_deref() {
        // Already resolved by spawn. If configuration changed during the spawn,
        // an unresolvable profile is not permission to use the base selection.
        match crate::agent_profile::resolve_profile(name, &crate::config::config().agents) {
            Ok(profile) => {
                allowed = crate::tool::intersect_tool_allowlists(
                    allowed.as_ref(),
                    profile.tools.as_ref(),
                );
                disabled.extend(profile.exclude_tools);
            }
            Err(error) => {
                crate::logging::warn(&format!(
                    "refusing tools for unresolved spawn profile: {error}"
                ));
                allowed = Some(HashSet::new());
            }
        }
    }
    grant.tools = allowed.map(sorted);
    grant.exclude_tools = sorted(disabled);
}

fn sorted(names: HashSet<String>) -> Vec<String> {
    let mut names: Vec<_> = names.into_iter().collect();
    names.sort();
    names
}
