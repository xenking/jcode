use super::*;
use anyhow::Result;

#[test]
fn initial_session_context_is_persisted_once_and_not_overwritten() {
    let mut session = Session::create_with_id(
        "session_context_test".to_string(),
        None,
        Some("Session context".to_string()),
    );

    assert!(session.ensure_initial_session_context_message());
    assert_eq!(session.messages.len(), 1);
    let first = session.messages[0].content_preview();
    assert!(first.contains("# Session Context"));
    assert!(first.contains("OS:"));
    assert_eq!(
        session.messages[0].display_role,
        Some(StoredDisplayRole::System)
    );

    assert!(!session.ensure_initial_session_context_message());
    assert_eq!(session.messages.len(), 1);

    session.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "hello".to_string(),
            cache_control: None,
        }],
    );
    assert!(!session.ensure_initial_session_context_message());
    assert_eq!(session.messages.len(), 2);
}

#[test]
fn initial_session_context_preserves_explicitly_bound_cwd_when_inserted() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let cwd = directory.path().display().to_string();
    let mut session = Session::create_with_id("session_explicit_context".into(), None, None);
    session.working_dir = Some(cwd.clone());

    assert!(session.ensure_initial_session_context_message());
    assert_eq!(session.working_dir.as_deref(), Some(cwd.as_str()));
    assert!(
        session.messages[0]
            .content_preview()
            .contains(&format!("Working directory: {cwd}"))
    );
    Ok(())
}

#[test]
fn initial_session_context_can_refresh_before_real_conversation() -> Result<()> {
    let first_dir = tempfile::tempdir()?;
    let second_dir = tempfile::tempdir()?;
    let first = first_dir.path().display().to_string();
    let second = second_dir.path().display().to_string();
    let mut session = Session::create_with_id("session_refresh_context".into(), None, None);
    session.working_dir = Some(first.clone());
    assert!(session.ensure_initial_session_context_message());
    assert!(
        session.messages[0]
            .content_preview()
            .contains(&format!("Working directory: {first}"))
    );

    session.working_dir = Some(second.clone());
    assert!(session.refresh_initial_session_context_message());
    let refreshed = session.messages[0].content_preview();
    assert!(refreshed.contains(&format!("Working directory: {second}")));
    assert!(!refreshed.contains(&format!("Working directory: {first}")));
    Ok(())
}

#[test]
fn initial_session_context_does_not_refresh_after_real_conversation() -> Result<()> {
    let first_dir = tempfile::tempdir()?;
    let second_dir = tempfile::tempdir()?;
    let first = first_dir.path().display().to_string();
    let second = second_dir.path().display().to_string();
    let mut session = Session::create_with_id("session_freeze_context".into(), None, None);
    session.working_dir = Some(first.clone());
    assert!(session.ensure_initial_session_context_message());
    session.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "hello".into(),
            cache_control: None,
        }],
    );

    session.working_dir = Some(second.clone());
    assert!(!session.refresh_initial_session_context_message());
    let original = session.messages[0].content_preview();
    assert!(original.contains(&format!("Working directory: {first}")));
    assert!(!original.contains(&format!("Working directory: {second}")));
    Ok(())
}

#[test]
fn existing_non_empty_session_does_not_get_retroactive_session_context() {
    let mut session = Session::create_with_id(
        "session_context_existing_test".to_string(),
        None,
        Some("Existing".to_string()),
    );
    session.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "already started".to_string(),
            cache_control: None,
        }],
    );

    assert!(!session.ensure_initial_session_context_message());
    assert_eq!(session.messages.len(), 1);
    assert!(
        !session.messages[0]
            .content_preview()
            .contains("# Session Context")
    );
}
