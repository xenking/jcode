//! Wire handler for `list_skills`: what a new session in a folder would offer.
//!
//! A Desktop draft on another machine shows that machine's skills in its `+`
//! menu before any session exists there, so this reads the daemon's shared
//! registry with the folder's project skills on top, as a session would.

use crate::protocol::ServerEvent;

pub(super) async fn reply(id: u64, working_dir: Option<String>) -> ServerEvent {
    let listing = tokio::task::spawn_blocking(move || {
        let working_dir = working_dir
            .filter(|dir| !dir.trim().is_empty())
            .map(std::path::PathBuf::from);
        if working_dir.as_deref().is_some_and(|dir| !dir.is_absolute()) {
            return Err("working_dir must be an absolute path".to_owned());
        }
        let registry = crate::skill::SkillRegistry::effective_for_working_dir(
            &crate::skill::SkillRegistry::shared_snapshot(),
            working_dir.as_deref(),
        );
        Ok(registry
            .list()
            .into_iter()
            .map(crate::skill::Skill::listing_entry)
            .collect())
    })
    .await
    .map_err(|error| error.to_string())
    .and_then(|listing| listing);
    match listing {
        Ok(skills) => ServerEvent::SkillList { id, skills },
        Err(message) => ServerEvent::Error {
            id,
            message: format!("Skill list failed: {message}"),
            retry_after_secs: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lists_project_skills_for_the_folder_and_refuses_relative_paths() {
        let project = tempfile::tempdir().unwrap();
        let skill = project.path().join(".jcode/skills/draft-probe");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: draft-probe\ndescription: Listed before a session exists\n---\nBody\n",
        )
        .unwrap();
        let event = reply(1, Some(project.path().display().to_string())).await;
        let ServerEvent::SkillList { id, skills } = event else {
            panic!("expected a skill list, got {event:?}");
        };
        assert_eq!(id, 1);
        let probe = skills
            .iter()
            .find(|skill| skill["name"] == "draft-probe")
            .expect("the folder's project skill is listed");
        assert_eq!(probe["description"], "Listed before a session exists");
        assert!(matches!(
            reply(2, Some("relative/dir".into())).await,
            ServerEvent::Error { id: 2, .. }
        ));
    }
}
