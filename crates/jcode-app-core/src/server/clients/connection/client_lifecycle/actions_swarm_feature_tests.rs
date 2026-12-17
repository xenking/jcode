use jcode_swarm_core::{SwarmLifecycleStatus, SwarmMemberRecord, SwarmRole};

use super::*;
use crate::server::SwarmMember;

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn toggling_swarm_publishes_governance_membership_without_electing_a_coordinator() {
    struct RestoreHome(Option<std::ffi::OsString>);
    impl Drop for RestoreHome {
        fn drop(&mut self) {
            match self.0.take() {
                Some(old) => crate::env::set_var("JCODE_HOME", old),
                None => crate::env::remove_var("JCODE_HOME"),
            }
        }
    }
    let _guard = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _restore = RestoreHome(jcode_env::var_os("JCODE_HOME"));
    crate::env::set_var("JCODE_HOME", home.path());

    let (reply, mut replies) = mpsc::unbounded_channel();
    let (events, mut live) = broadcast::channel(8);
    let session = "session_swarm_feature_test";
    let member = SwarmMember::from_record(
        SwarmMemberRecord {
            session_id: session.into(),
            working_dir: Some(home.path().into()),
            swarm_id: None,
            swarm_enabled: false,
            status: SwarmLifecycleStatus::Ready,
            detail: None,
            task_label: None,
            friendly_name: Some("duck".into()),
            report_back_to_session_id: None,
            latest_completion_report: None,
            role: SwarmRole::from("agent".to_owned()),
            is_headless: false,
        },
        reply.clone(),
    );
    let state = SwarmState {
        members: Arc::new(RwLock::new([(session.into(), member)].into())),
        swarms_by_id: Arc::default(),
        plans: Arc::default(),
        coordinators: Arc::default(),
    };
    let feature = SwarmFeature {
        state,
        channels: &Arc::default(),
        channels_by_session: &Arc::default(),
        history: &Arc::default(),
        counter: &Arc::default(),
        events: &events,
    };
    let mut enabled = false;
    feature.apply(42, session, true, &mut enabled, &reply).await;
    assert!(enabled);
    assert!(feature.state.coordinators.read().await.is_empty());
    let swarm = swarm_id_for_session(session).unwrap();
    let members = feature.state.members.read().await;
    assert_eq!(members[session].swarm_id.as_deref(), Some(swarm.as_str()));
    assert_eq!(members[session].role, "agent");
    drop(members);
    assert!(
        std::iter::from_fn(|| replies.try_recv().ok())
            .any(|event| matches!(event, ServerEvent::Done { id: 42 }))
    );
    let joined = live.try_recv().unwrap();
    assert!(matches!(joined.event, SwarmEventType::MemberChange { action } if action == "joined"));
    assert_eq!(joined.session_id, session);
    assert_eq!(joined.swarm_id.as_deref(), Some(swarm.as_str()));
    assert_eq!(joined.session_name.as_deref(), Some("duck"));

    // Repeated settings writes must not invent a second membership event.
    feature.apply(43, session, true, &mut enabled, &reply).await;
    assert!(matches!(
        live.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    feature
        .apply(44, session, false, &mut enabled, &reply)
        .await;
    assert!(!enabled);
    assert!(
        feature.state.members.read().await[session]
            .swarm_id
            .is_none()
    );
    let left = live.try_recv().unwrap();
    assert!(matches!(left.event, SwarmEventType::MemberChange { action } if action == "left"));
    assert_eq!(left.session_id, session);
    assert_eq!(left.swarm_id, Some(swarm));
    assert!(left.id > joined.id);
    assert_eq!(feature.history.read().await.len(), 2);
}
