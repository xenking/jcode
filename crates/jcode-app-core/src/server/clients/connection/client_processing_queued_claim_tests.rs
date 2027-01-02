use super::{QueuedPromptClaimGuard, explicit_routing_cancel};
use jcode_agent_runtime::{QueuedMessageMode as Mode, SoftInterruptMessage, SoftInterruptSource};
use std::sync::{Arc, Mutex};

struct RestoreHome(Option<std::ffi::OsString>);

impl Drop for RestoreHome {
    fn drop(&mut self) {
        match self.0.take() {
            Some(value) => jcode_base::env::set_var("JCODE_HOME", value),
            None => jcode_base::env::remove_var("JCODE_HOME"),
        }
    }
}

fn message(id: &str, mode: Mode, source: SoftInterruptSource) -> SoftInterruptMessage {
    SoftInterruptMessage {
        author: None,
        attachments: vec![],
        content: id.into(),
        system_reminder: None,
        active_skill: None,
        images: vec![],
        urgent: false,
        source,
        mode,
        client_id: Some(id.into()),
        editing_by: None,
    }
}

#[test]
fn only_typed_cancel_is_treated_as_a_cancel() {
    use jcode_base::routing_service::RouteError;
    let cancelled = anyhow::Error::new(RouteError::Cancelled).context("routing");
    let blocked = anyhow::Error::new(RouteError::Blocked(
        "turn cancelled at the routing gate".into(),
    ))
    .context("routing");
    assert!(explicit_routing_cancel(&cancelled));
    assert!(!explicit_routing_cancel(&blocked));
}

#[test]
fn cancelled_claim_removes_only_its_in_flight_user_entries_and_persists_others() {
    let _lock = jcode_base::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_base::env::var_os("JCODE_HOME"));
    jcode_base::env::set_var("JCODE_HOME", home.path());
    let queue = Arc::new(Mutex::new(vec![
        message("cancelled", Mode::InFlightQueue, SoftInterruptSource::User),
        message("other", Mode::Queue, SoftInterruptSource::User),
        message("other-flight", Mode::InFlight, SoftInterruptSource::User),
        message("cancelled", Mode::InFlight, SoftInterruptSource::System),
    ]));
    let guard = QueuedPromptClaimGuard {
        queue: Arc::clone(&queue),
        client_ids: vec!["cancelled".into()],
        session_id: "routing-cancel-test".into(),
    };
    guard.cancel().unwrap();
    drop(guard);
    let remaining = queue.lock().unwrap();
    assert_eq!(remaining.len(), 3);
    assert_eq!(remaining[0].content, "other");
    assert_eq!(remaining[1].content, "other-flight");
    assert_eq!(remaining[2].source, SoftInterruptSource::System);
    assert_eq!(remaining[2].mode, Mode::InFlight);
    let persisted = crate::soft_interrupt_store::load("routing-cancel-test").unwrap();
    assert_eq!(persisted.len(), 3);
    assert_eq!(persisted[0].content, "other");
    assert_eq!(persisted[1].content, "other-flight");
}

#[test]
fn dropping_an_uncancelled_claim_restores_only_its_message() {
    let queue = Arc::new(Mutex::new(vec![
        message("held", Mode::InFlightQueue, SoftInterruptSource::User),
        message("other", Mode::InFlight, SoftInterruptSource::User),
    ]));
    drop(QueuedPromptClaimGuard {
        queue: Arc::clone(&queue),
        client_ids: vec!["held".into()],
        session_id: "unused".into(),
    });
    let remaining = queue.lock().unwrap();
    assert_eq!(remaining[0].mode, Mode::Queue);
    assert_eq!(remaining[1].mode, Mode::InFlight);
}

#[test]
fn failed_persistence_keeps_cancelled_and_other_prompts() {
    let _lock = jcode_base::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_base::env::var_os("JCODE_HOME"));
    jcode_base::env::set_var("JCODE_HOME", home.path());
    std::fs::write(
        home.path().join("pending-soft-interrupts"),
        "not a directory",
    )
    .unwrap();
    let queue = Arc::new(Mutex::new(vec![
        message("held", Mode::InFlightQueue, SoftInterruptSource::User),
        message("other", Mode::Queue, SoftInterruptSource::User),
    ]));
    let guard = QueuedPromptClaimGuard {
        queue: Arc::clone(&queue),
        client_ids: vec!["held".into()],
        session_id: "routing-cancel-test".into(),
    };
    assert!(guard.cancel().is_err());
    drop(guard);
    let remaining = queue.lock().unwrap();
    assert_eq!(remaining.len(), 2);
    assert_eq!(remaining[0].content, "held");
    assert_eq!(remaining[0].mode, Mode::Queue);
    assert_eq!(remaining[1].content, "other");
}

#[path = "queued_media_tests.rs"]
mod media;

#[test]
fn failed_admission_disarms_only_the_rejected_prompt_across_restart() {
    let _lock = jcode_base::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_base::env::var_os("JCODE_HOME"));
    jcode_base::env::set_var("JCODE_HOME", home.path());
    let sid = "failed-admission";
    let mut failed = message("failed", Mode::InFlight, SoftInterruptSource::User);
    failed.urgent = true;
    failed.active_skill = Some("deleted".into());
    let mut later = message("next", Mode::Queue, SoftInterruptSource::User);
    later.urgent = true;
    let queue = Arc::new(Mutex::new(vec![failed, later]));
    let mut guard = QueuedPromptClaimGuard {
        queue: queue.clone(),
        client_ids: vec!["failed".into()],
        session_id: sid.into(),
    };
    guard.restore(true);
    drop(guard);
    for items in [
        queue.lock().unwrap().clone(),
        crate::soft_interrupt_store::load(sid).unwrap(),
    ] {
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].mode, Mode::AfterYield);
        assert_eq!(items[0].active_skill.as_deref(), Some("deleted"));
        assert!(!items[0].starts_after_stop());
        assert!(items[1].starts_after_stop());
    }
}
