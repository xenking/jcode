//! Skills compiled into the binary so they exist on every install, whatever is
//! in the user's skills dirs or cwd. They load first, so any same-named skill
//! from a plugin, `~/.agents`, `~/.jcode` or the project overrides them whole.

use super::{Arc, PathBuf, SkillRegistry, SkillSource};

const BUILTIN_SKILLS: &[(&str, &str)] = &[
    ("native-ui", include_str!("../builtin_skills/native-ui.md")),
    (
        "cross-machine-swarm",
        include_str!("../../builtin_skills/cross-machine-swarm.md"),
    ),
];

impl SkillRegistry {
    pub(super) fn insert_builtin_skills(&mut self) {
        for (name, content) in BUILTIN_SKILLS {
            match Self::parse_skill_content(
                content,
                PathBuf::from(format!("builtin:{name}/SKILL.md")),
                SkillSource::Bundled,
            ) {
                Ok(skill) => {
                    self.skills.insert(skill.name.clone(), Arc::new(skill));
                }
                Err(error) => {
                    crate::logging::warn(&format!("Bad built-in skill '{name}': {error}"));
                }
            }
        }
    }
}
