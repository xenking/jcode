#[test]
fn history_reload_recovery_does_not_mark_delivered_until_continuation_is_accepted() -> Result<()> {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::TempDir::new()?;
    let runtime = tempfile::TempDir::new()?;
    let _guard = ReloadHistoryEnvGuard::new(home.path(), runtime.path());
    let session_id = "session_history_store_owned";
    super::super::reload_recovery::persist_intent(
        "reload-store-owned",
        session_id,
        super::super::reload_recovery::ReloadRecoveryRole::InterruptedPeer,
        crate::tool::selfdev::ReloadRecoveryDirective {
            reconnect_notice: Some("stored notice".to_string()),
            continuation_message: "stored continuation".to_string(),
        },
        "test store intent",
    )?;

    let Some(snapshot) = super::history_reload_recovery_snapshot(session_id) else {
        anyhow::bail!("server-owned recovery intent should be used");
    };
    assert_eq!(snapshot.continuation_message, "stored continuation");
    assert!(
        super::super::reload_recovery::has_pending_for_session(session_id),
        "building a History payload must not consume the intent; the client may disconnect before queuing it"
    );

    let Some(snapshot_again) = super::history_reload_recovery_snapshot(session_id) else {
        anyhow::bail!("pending server-owned recovery intent should be re-emitted until accepted");
    };
    assert_eq!(snapshot_again.continuation_message, "stored continuation");

    assert!(
        !super::super::reload_recovery::mark_delivered_if_matching_continuation(
            session_id,
            "different continuation",
            "unit_test_mismatch",
        )?,
        "mismatched reminders must not consume a pending reload recovery intent"
    );
    assert!(super::super::reload_recovery::has_pending_for_session(
        session_id
    ));

    assert!(
        super::super::reload_recovery::mark_delivered_if_matching_continuation(
            session_id,
            "stored continuation",
            "unit_test_accept",
        )?,
        "matching accepted continuation should mark the recovery intent delivered"
    );
    assert!(
        !super::super::reload_recovery::has_pending_for_session(session_id),
        "accepted continuation should consume the durable pending intent"
    );
    // Leftover initiating context and interrupted-session evidence must not
    // recreate a continuation that the durable store says was consumed.
    crate::tool::selfdev::ReloadContext {
        task_context: Some("finish reload task".to_string()),
        version_before: "before".to_string(),
        version_after: "after".to_string(),
        session_id: session_id.to_string(),
        timestamp: chrono::Utc::now().to_rfc3339(),
    }
    .save()?;
    assert!(
        super::history_reload_recovery_snapshot(session_id).is_none(),
        "delivered intent must override leftover context and interruption evidence"
    );
    assert!(
        super::history_reload_recovery_snapshot(session_id).is_none(),
        "delivered server-owned recovery intent should no longer be emitted"
    );
    super::super::reload_recovery::persist_intent(
        "reload-next",
        session_id,
        super::super::reload_recovery::ReloadRecoveryRole::Initiator,
        crate::tool::selfdev::ReloadRecoveryDirective {
            reconnect_notice: None,
            continuation_message: "new reload continuation".to_string(),
        },
        "next reload",
    )?;
    assert_eq!(
        super::history_reload_recovery_snapshot(session_id)
            .unwrap()
            .continuation_message,
        "new reload continuation"
    );
    Ok(())
}
