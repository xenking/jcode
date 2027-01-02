use super::{
    AUTO_RESTORE_CRASH_MAX_AGE_HOURS, arm_auto_restore_from_recent_crashes,
    capture_current_snapshot, clear_snapshot, load_snapshot, save_current_snapshot,
};
use crate::session::Session;
use chrono::Utc;
#[test]
fn capture_current_snapshot_includes_active_sessions_only() {
    if crate::isolated_test::ran_in_child() {
        return;
    }

    let mut active = Session::create(None, Some("Active".to_string()));
    active.apply_workspace(crate::session::Workspace {
        working_dir: Some("/tmp".to_string()),
        ..active.workspace()
    });
    active.mark_active_with_pid(std::process::id());
    active.save().expect("save active session");

    let mut closed = Session::create(None, Some("Closed".to_string()));
    closed.mark_closed();
    closed.save().expect("save closed session");

    let snapshot = capture_current_snapshot().expect("capture snapshot");
    assert_eq!(snapshot.sessions.len(), 1);
    assert_eq!(snapshot.sessions[0].session_id, active.id());
    assert_eq!(snapshot.sessions[0].working_dir.as_deref(), Some("/tmp"));
}

#[test]
fn save_and_load_snapshot_round_trip() {
    if crate::isolated_test::ran_in_child() {
        return;
    }

    let mut active = Session::create(None, Some("Restore Me".to_string()));
    active.mark_active_with_pid(std::process::id());
    active.save().expect("save active session");

    let saved = save_current_snapshot().expect("save snapshot");
    let loaded = load_snapshot().expect("load snapshot");
    assert_eq!(saved.sessions.len(), 1);
    assert_eq!(loaded.sessions.len(), 1);
    assert!(!loaded.auto_restore_on_next_start);
    assert_eq!(loaded.sessions[0].session_id, active.id());
}

#[test]
fn set_auto_restore_updates_saved_snapshot() {
    if crate::isolated_test::ran_in_child() {
        return;
    }

    let mut active = Session::create(None, Some("Auto Restore".to_string()));
    active.mark_active_with_pid(std::process::id());
    active.save().expect("save active session");
    save_current_snapshot().expect("save snapshot");

    assert!(super::set_auto_restore_on_next_start(true).expect("set auto restore"));
    let loaded = load_snapshot().expect("load snapshot");
    assert!(loaded.auto_restore_on_next_start);
}

#[test]
fn clear_snapshot_removes_saved_file() {
    if crate::isolated_test::ran_in_child() {
        return;
    }

    let mut active = Session::create(None, Some("Clear Me".to_string()));
    active.mark_active_with_pid(std::process::id());
    active.save().expect("save active session");
    save_current_snapshot().expect("save snapshot");

    assert!(clear_snapshot().expect("clear snapshot"));
    assert!(load_snapshot().is_err());
}

#[test]
fn arm_auto_restore_from_recent_crashes_captures_dead_active_sessions() {
    if crate::isolated_test::ran_in_child() {
        return;
    }

    let mut child = jcode_env::command("sh")
        .arg("-c")
        .arg("exit 0")
        .spawn()
        .expect("spawn child");
    let dead_pid = child.id();
    let _ = child.wait().expect("wait for child");

    let mut crashed = Session::create_with_id(
        "session_auto_restore_crash".to_string(),
        None,
        Some("Crash Me".to_string()),
    );
    crashed.apply_workspace(crate::session::Workspace {
        working_dir: Some("/tmp".to_string()),
        ..crashed.workspace()
    });
    crashed.mark_active_with_pid(dead_pid);
    crashed.save().expect("save crashed session");

    let snapshot = arm_auto_restore_from_recent_crashes()
        .expect("arm crash snapshot")
        .expect("expected crash snapshot");
    assert!(snapshot.auto_restore_on_next_start);
    assert_eq!(snapshot.sessions.len(), 1);
    assert_eq!(snapshot.sessions[0].session_id, crashed.id());
    assert_eq!(snapshot.sessions[0].working_dir.as_deref(), Some("/tmp"));

    let persisted = load_snapshot().expect("load persisted snapshot");
    assert!(persisted.auto_restore_on_next_start);
    assert_eq!(persisted.sessions.len(), 1);

    let refreshed = Session::load(crashed.id()).expect("reload crashed session");
    assert!(matches!(
        refreshed.status(),
        crate::session::SessionStatus::Crashed { .. }
    ));
}

#[test]
fn arm_auto_restore_from_recent_crashes_ignores_old_crashes() {
    if crate::isolated_test::ran_in_child() {
        return;
    }

    let mut child = jcode_env::command("sh")
        .arg("-c")
        .arg("exit 0")
        .spawn()
        .expect("spawn child");
    let dead_pid = child.id();
    let _ = child.wait().expect("wait for child");

    let mut crashed = Session::create_with_id(
        "session_old_auto_restore_crash".to_string(),
        None,
        Some("Old Crash".to_string()),
    );
    let old_ts = Utc::now() - chrono::Duration::hours(AUTO_RESTORE_CRASH_MAX_AGE_HOURS + 2);
    crashed.set_updated_at_for_tests(old_ts);
    crashed.set_last_active_at_for_tests(Some(old_ts));
    crashed.set_status_for_tests(crate::session::SessionStatus::Active);
    crashed.last_pid = Some(dead_pid);
    crashed.save().expect("save stale active session");
    let active_dir = crate::storage::jcode_dir()
        .expect("jcode dir")
        .join("active_pids");
    std::fs::create_dir_all(&active_dir).expect("create active pid dir");
    std::fs::write(active_dir.join(crashed.id()), dead_pid.to_string())
        .expect("write active pid file");

    assert!(
        arm_auto_restore_from_recent_crashes()
            .expect("arm stale crash snapshot")
            .is_none()
    );
    assert!(load_snapshot().is_err());
}
