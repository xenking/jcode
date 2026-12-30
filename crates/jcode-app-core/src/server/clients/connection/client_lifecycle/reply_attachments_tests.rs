use super::{
    Arc, HashMap, NotifySessionContext, ServerEvent, SplitTestHome, empty_swarm_status_state, mpsc,
};
use crate::server::session_notifications::handle_applet_action;

#[tokio::test]
async fn reply_attachments_require_a_current_express_submit_and_do_not_duplicate_owner_messages() {
    use crate::applets::{self, Home, OwnerWait, OwnerWaitOutcome};
    use crate::protocol::{AttachedReply, Request};
    use jcode_applet_types::{Instance, Lifetime, Placement, Scope};
    use serde_json::json;

    let _guard = crate::storage::lock_test_env();
    let _home = SplitTestHome::new();
    let sid = "express-reply";
    let mut card = Instance {
        id: "review".into(),
        applet: "agent".into(),
        placement: Placement::Sidebar,
        scope: Scope::Session {
            session_id: sid.into(),
        },
        lifetime: Lifetime::Session,
        document: serde_json::from_value(
            json!({"title":"Review","revision":1,"view":{"type":"text","text":"loading"}}),
        )
        .unwrap(),
    };
    card.document.view = jcode_applet_types::compile_express(
        r#"root = Form([{"type":"input","bind":"note","field":{"label":"Note"}},{"type":"button","key":"ok","label":"Submit","on_press":{"action":"send"}}])"#,
    ).unwrap();
    let wait = OwnerWait::new(
        "call".into(),
        chrono::Utc::now().timestamp_millis() + 60_000,
    );
    let mounted = applets::mount_waiting(&Home::own(sid), card, Some(wait)).unwrap();
    let sessions = Arc::new(crate::server::session_manager::SessionManager::from_agents(
        HashMap::new(),
    ));
    let (client_event_tx, mut events) = mpsc::unbounded_channel();
    let (swarms_by_id, event_history, event_counter, swarm_event_tx) = empty_swarm_status_state();
    for (rev, key, bind, ok) in [
        (2, "ok", "note", false),
        (1, "other", "note", false),
        (1, "ok", "other", false),
        (1, "ok", "note", true),
        (1, "ok", "note", false),
    ] {
        let request:Request = serde_json::from_value(json!({
            "type":"reply_with_attachments","session_id":sid,"id":8,
            "reply":{"kind":"applet","instance":"review","revision":rev,"source_key":key,
                "action":{"action":"send"},"state":{"note":"Input [#file 1]","other":"ignored"}},
            "attachments":[{"target":{"kind":"field","bind":bind},"file":{"type":"file","mime":"text/plain","name":"test.txt","size":3,"data":"YWJj"}}],
        })).unwrap();
        assert!(!format!("{request:?}").contains("YWJj"));
        let Request::ReplyWithAttachments {
            id,
            session_id,
            reply,
            attachments,
        } = request
        else {
            panic!()
        };
        let AttachedReply::Applet {
            instance,
            revision,
            action,
            state,
            source_key,
        } = *reply
        else {
            panic!()
        };
        handle_applet_action(
            id,
            session_id,
            instance,
            action,
            state,
            source_key,
            Some((revision, attachments)),
            NotifySessionContext {
                sessions: &sessions,
                soft_interrupt_queues: &Default::default(),
                swarm_members: &Default::default(),
                swarms_by_id: &swarms_by_id,
                event_history: &event_history,
                event_counter: &event_counter,
                swarm_event_tx: &swarm_event_tx,
                client_event_tx: &client_event_tx,
            },
        )
        .await;
        let response = events.try_recv().unwrap();
        assert_eq!(
            matches!(response, ServerEvent::Done { id: 8 }),
            ok,
            "{response:?}"
        );
        if !ok {
            assert!(matches!(response, ServerEvent::Error { id: 8, .. }));
        }
        if !ok && (rev != 1 || key != "ok" || bind != "note") {
            assert_eq!(applets::snapshot_for_session(sid).unwrap(), mounted);
        }
        assert!(events.try_recv().is_err());
    }
    let (_, wait) = applets::owner_wait_for_call(sid, "call").unwrap().unwrap();
    let OwnerWaitOutcome::Answered(text) = wait.outcome else {
        panic!()
    };
    assert!(text.contains("Input [#file 1]"));
    assert_eq!(text.matches("session-file://").count(), 1);
    assert!(text.contains("test.txt") && !text.contains("YWJj"));
    let snapshot = applets::snapshot_for_session(sid).unwrap();
    let state = snapshot.instances[0].document.state.to_string();
    assert!(!state.contains("session-file://") && !state.contains("YWJj"));
    let count = crate::session::tool_result_dir(sid)
        .unwrap()
        .read_dir()
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("reply-"))
        .count();
    assert_eq!(count, 1);
}
