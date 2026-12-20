/// Whether a skill with this name and no explicit `mode:` frontmatter is a
/// session mode. Every client (TUI picker, Desktop picker, runtime snapshot)
/// classifies through this one rule, so a skill never shows as a mode in one
/// place and as a plain skill in another.
pub fn name_implies_mode(name: &str) -> bool {
    name.ends_with("-mode")
}

/// These workflows each choose the next step for the session. Other pins
/// (for example native-ui) augment a workflow and survive switching it.
pub fn is_workflow_mode(name: &str) -> bool {
    matches!(name, "poteto-mode" | "matt-mode" | "egm-mode")
}

pub fn toggle_session_mode(pins: &mut Vec<String>, name: &str) {
    if let Some(index) = pins.iter().position(|pin| pin == name) {
        pins.remove(index);
    } else {
        if is_workflow_mode(name) {
            pins.retain(|pin| !is_workflow_mode(pin));
        }
        pins.push(name.to_owned());
    }
}

pub(super) fn package(
    declared: Option<String>,
    path: &std::path::Path,
    bundled: bool,
) -> Option<String> {
    declared.filter(|p| !p.trim().is_empty()).or_else(|| {
        if bundled || path.file_name()? != "SKILL.md" {
            return None;
        }
        let dir = path.parent()?;
        [
            (".pstack-upstream", "Poteto"),
            (".egm-upstream", "EGM"),
            (".mattpocock-upstream", "Matt"),
        ]
        .into_iter()
        .find_map(|(marker, family)| dir.join(marker).is_file().then(|| family.to_owned()))
    })
}
