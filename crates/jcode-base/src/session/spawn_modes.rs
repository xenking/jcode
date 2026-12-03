use super::*;
use anyhow::Result;

/// Resolve the same registry as slash commands, in the child's workspace.
pub fn resolve_spawn_modes(names: &[String], cwd: Option<&Path>) -> Result<Vec<String>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let registry = crate::skill::SkillRegistry::effective_for_working_dir(
        &crate::skill::SkillRegistry::shared_snapshot(),
        cwd,
    );
    let mut resolved = Vec::with_capacity(names.len());
    for name in names {
        let name = name.trim().trim_start_matches('/');
        anyhow::ensure!(
            registry.get(name).is_some(),
            crate::skill::unknown_skill_message(name)
        );
        if !resolved.iter().any(|existing| existing == name) {
            resolved.push(name.to_owned());
        }
    }
    Ok(resolved)
}

impl Session {
    /// Pin the grants before the first turn, using the same system reminder as
    /// a user's `/mode` selection. A grant with no modes can inherit normally.
    pub fn pin_granted_modes(&mut self) -> Result<()> {
        let names = self
            .spawn_grant()
            .map_or(&[][..], |grant| grant.modes.as_slice());
        if names.is_empty() {
            return Ok(());
        }
        let cwd = self.working_dir.as_deref().map(Path::new);
        let registry = crate::skill::SkillRegistry::effective_for_working_dir(
            &crate::skill::SkillRegistry::shared_snapshot(),
            cwd,
        );
        let announcement = Self::render_pinned_skill_announcement(names, |name| {
            registry.get(name).map(|skill| skill.render_prompt("", cwd))
        })
        .ok_or_else(|| anyhow::anyhow!("a granted mode is no longer installed"))?;
        self.set_pinned_skill_names(names.to_vec());
        self.add_message_with_display_role(
            Role::User,
            vec![ContentBlock::Text {
                text: announcement,
                cache_control: None,
            }],
            Some(StoredDisplayRole::System),
        );
        Ok(())
    }
}
