//! Snapshot preparation for session split and transfer actions.

use super::*;
use crate::session::Inherit;

pub(super) fn clone_split_session(
    parent_session_id: &str,
    live_parent: Option<&Session>,
) -> anyhow::Result<(String, String)> {
    let child = snapshot_child_session(parent_session_id, live_parent, false, None, false)?;
    Ok((child.id().to_owned(), child.display_name().to_string()))
}

/// Fork a saved conversation and its runtime settings for another client surface.
pub fn fork_session(
    parent_session_id: &str,
    working_dir: Option<&str>,
) -> anyhow::Result<(String, String)> {
    let working_dir = working_dir.map(str::trim).filter(|dir| !dir.is_empty());
    if let Some(dir) = working_dir
        && !std::path::Path::new(dir).is_absolute()
    {
        anyhow::bail!("fork working directory must be absolute: {dir}");
    }
    let child = snapshot_child_session(parent_session_id, None, false, working_dir, true)?;
    Ok((child.id().to_owned(), child.display_name().to_string()))
}

fn snapshot_child_session(
    parent_session_id: &str,
    live_parent: Option<&Session>,
    side_question: bool,
    working_dir: Option<&str>,
    copy_runtime_state: bool,
) -> anyhow::Result<Session> {
    // Keep the persisted snapshot authoritative, including while the parent is
    // busy. A brand-new Agent may not have saved anything yet, however. Only a
    // missing snapshot permits an in-memory fallback, never corrupt/unreadable
    // history or a session belonging to a different client.
    let parent = Session::load(parent_session_id).or_else(|error| {
        let missing = error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound);
        match live_parent.filter(|parent| missing && parent.id() == parent_session_id) {
            Some(parent) => Ok(parent.clone()),
            None => Err(error),
        }
    })?;

    anyhow::ensure!(
        parent.id() == parent_session_id,
        "fork source identity mismatch"
    );
    copy_session_snapshot(
        &parent,
        side_question,
        working_dir,
        copy_runtime_state,
        false,
    )
}

pub(in crate::server) fn fork_mobile_session(
    parent: &Session,
    cwd: &str,
) -> anyhow::Result<Session> {
    copy_session_snapshot(parent, false, Some(cwd), true, true)
}

fn copy_session_snapshot(
    parent: &Session,
    side_question: bool,
    working_dir: Option<&str>,
    copy_runtime_state: bool,
    mobile: bool,
) -> anyhow::Result<Session> {
    let parent_session_id = parent.id();
    let mut child = Session::create(Some(parent_session_id.to_string()), None);
    if mobile {
        child.created_from_phone = true;
    }
    child.tool_allowlist.clone_from(&parent.tool_allowlist);
    child.inherit_messages(parent)?;
    child.inherit_from(
        parent,
        Inherit::COMPACTION
            | Inherit::SYSTEM_PROMPT
            | Inherit::WORKING_DIR
            // Keep the same provider account. Replayed provider-native blocks
            // (Anthropic web search `encrypted_content`) are bound to the account
            // that produced them, and another account rejects the whole request
            // with a 400.
            | Inherit::ROUTE,
    );
    if let Some(working_dir) = working_dir {
        child.move_working_dir(Some(working_dir.to_owned()));
    }
    if copy_runtime_state {
        child.inherit_from(
            parent,
            Inherit::LIMITS
                | Inherit::SUBAGENT_MODEL
                | Inherit::AGENT_MODEL_OVERRIDES
                | Inherit::AUTONOMY
                | Inherit::BUILD_UNDER_TEST,
        );
    }
    child.mark_closed_unregistered();
    // The parent agent keeps ownership of any in-flight request; tell the
    // forked agent so it treats the next prompt as fresh work instead of
    // continuing (and duplicating) the parent's current turn.
    if side_question {
        child.append_fork_notice(parent_session_id, parent.display_name());
        child.inherit_from(parent, Inherit::LIMITS);
        child.save_new_side_question()?;
    } else {
        crate::todo::save_session_fork(&mut child, parent_session_id, parent.display_name())?;
    }

    crate::session_env::inherit_session_env(parent_session_id, child.id());
    Ok(child)
}

pub(in crate::server) fn handle_split_side_question(
    id: u64,
    parent_session_id: &str,
    agent: &Arc<Mutex<Agent>>,
) -> ServerEvent {
    let idle_agent = agent.try_lock().ok();
    let built = match idle_agent.as_ref() {
        Some(idle) => Agent::read_session(idle, |session| {
            snapshot_child_session(parent_session_id, Some(session), true, None, false)
        }),
        None => snapshot_child_session(parent_session_id, None, true, None, false),
    };
    match built {
        Ok(child) => ServerEvent::SideQuestionForked {
            id,
            topic: child
                .side_question_topic()
                .expect("new side-question child"),
        },
        Err(error) => ServerEvent::Error {
            id,
            message: format!("Could not fork side question: {error:#}"),
            retry_after_secs: None,
        },
    }
}

pub(super) fn transfer_active_messages(session: &Session) -> Vec<crate::message::Message> {
    let start = session
        .compaction()
        .map(|state| state.compacted_count.min(session.message_count()))
        .unwrap_or(0);
    session
        .iter_messages_from(start)
        .map(crate::session::StoredMessage::to_provider_message)
        .collect()
}

pub(super) fn create_transfer_child_session(
    parent_session_id: &str,
    parent: &Session,
    compaction: Option<Arc<crate::session::StoredCompactionState>>,
) -> anyhow::Result<(String, String)> {
    let mut todos = crate::todo::load_todos(parent_session_id)?;
    // Background tasks belong to the source session. A fresh session must
    // reassess those results, not inherit foreign task IDs or their wakes.
    for todo in &mut todos {
        todo.waiting_on.clear();
        todo.waiting_reason = None;
    }
    let mut child = Session::create(Some(parent_session_id.to_string()), None);
    child.tool_allowlist.clone_from(&parent.tool_allowlist);
    child.inherit_from(
        parent,
        Inherit::SYSTEM_PROMPT
            | Inherit::WORKING_DIR
            | Inherit::ROUTE
            | Inherit::SUBAGENT_MODEL
            | Inherit::AUTONOMY
            | Inherit::BUILD_UNDER_TEST,
    );
    child.adopt_compaction(compaction.map(|state| (*state).clone()));
    child.forget_provider_session();
    child.mark_closed_unregistered();
    child.save()?;
    crate::todo::save_todos(child.id(), &todos)?;
    crate::session_env::inherit_session_env(parent_session_id, child.id());
    Ok((child.id().to_owned(), child.display_name().to_string()))
}
