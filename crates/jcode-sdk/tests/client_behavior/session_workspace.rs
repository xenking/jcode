use super::*;
use jcode_harness_api::{SESSION_FILE_REPLACE, SESSION_GIT_HEAD};
use jcode_sdk::{
    ErrorKind, SESSION_GIT_INDEX, SESSION_GIT_VIEW, SessionGitAction, SessionGitChange,
    SessionGitResult,
};

#[test]
fn workspace_capabilities_do_not_send_unsupported_operations_or_accept_foreign_head() {
    let mut client = fake_harness(|frame, writer| {
        let event = match &frame.request {
            ApiRequest::SessionGitHead { session_id } => ApiEvent::SessionGitHead {
                session_id: "current".into(),
                branch: Some("feature/demo".into()),
                head: if session_id == "current" {
                    "1".repeat(40)
                } else {
                    "2".repeat(40)
                },
            },
            ApiRequest::ReplaceSessionFile {
                session_id,
                path,
                expected_sha256,
                content,
            } => {
                assert_eq!(session_id, "current");
                assert_eq!(path, "src/lib.rs");
                assert_eq!(expected_sha256, &"a".repeat(64));
                assert!(content.is_none() || content.as_deref() == Some("value"));
                ApiEvent::Ok
            }
            _ => panic!("unexpected request"),
        };
        reply(frame, event, writer);
    });
    assert!(client.session_git_head("current").is_err());
    assert!(
        client
            .replace_session_file("current", "src/lib.rs", &"a".repeat(64), None)
            .is_err()
    );
    client
        .capabilities
        .extend([SESSION_GIT_HEAD.into(), SESSION_FILE_REPLACE.into()]);
    let error = client.session_git_head("other").unwrap_err();
    assert_eq!(error.kind, ErrorKind::UnexpectedReply);
    assert!(!format!("{error:?}").contains("feature/demo"));
    assert_eq!(
        client.session_git_head("current").unwrap(),
        (Some("feature/demo".into()), "1".repeat(40))
    );
    for text in [None, Some("value".into())] {
        client
            .replace_session_file("current", "src/lib.rs", &"a".repeat(64), text)
            .unwrap();
    }
}

#[test]
fn session_git_is_gated_and_matches_the_attachment_head_and_operation() {
    let mut client = fake_harness(|frame, writer| {
        let ApiRequest::SessionGit { session_id, action } = &frame.request else {
            panic!("unexpected request");
        };
        assert!(action.is_valid());
        let head = "a".repeat(40);
        let result =
            if session_id == "wrong_kind" || matches!(action, SessionGitAction::Diff { .. }) {
                SessionGitResult::Diff {
                    patch: "private-patch".into(),
                    head,
                }
            } else {
                SessionGitResult::Status {
                    branch: Some(
                        if session_id == "bad_ref" {
                            "a/../b"
                        } else {
                            "main"
                        }
                        .into(),
                    ),
                    head,
                    omitted: 0,
                    changes: vec![SessionGitChange {
                        path: if session_id == "bad_path" {
                            "x/../b"
                        } else {
                            "file"
                        }
                        .into(),
                        status: if session_id == "bad_status" {
                            "UU"
                        } else {
                            "??"
                        }
                        .into(),
                    }],
                }
            };
        let id = if session_id == "foreign" {
            "other".to_owned()
        } else {
            session_id.clone()
        };
        reply(
            frame,
            ApiEvent::SessionGit {
                session_id: id,
                result,
            },
            writer,
        );
    });
    let head = "a".repeat(40);
    let stage = SessionGitAction::Stage {
        path: "file".into(),
        status: "??".into(),
        expected_head: head.clone(),
    };
    assert!(client.session_git("s1", SessionGitAction::Status).is_err());
    client.capabilities.push(SESSION_GIT_INDEX.into());
    assert!(client.session_git("s1", stage.clone()).is_err());
    client.capabilities.retain(|cap| cap != SESSION_GIT_INDEX);
    client.capabilities.push(SESSION_GIT_VIEW.into());
    assert!(client.session_git("s1", stage.clone()).is_err());
    assert!(matches!(
        client.session_git("s1", SessionGitAction::Status).unwrap(),
        SessionGitResult::Status { .. }
    ));
    let diff = |expected_head| SessionGitAction::Diff {
        path: String::new(),
        staged: true,
        expected_head,
    };
    assert!(matches!(
        client.session_git("s1", diff(head.clone())).unwrap(),
        SessionGitResult::Diff { .. }
    ));
    assert!(client.session_git("s1", diff("b".repeat(40))).is_err());
    for id in ["foreign", "bad_ref", "bad_path", "bad_status", "wrong_kind"] {
        let error = client
            .session_git(id, SessionGitAction::Status)
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::UnexpectedReply);
        assert!(!format!("{error:?}").contains("private"));
    }
    client.capabilities.push(SESSION_GIT_INDEX.into());
    assert!(client.session_git("s1", stage).is_ok());
    let unstage = SessionGitAction::Unstage {
        path: "file".into(),
        status: "A ".into(),
        expected_head: head,
    };
    assert!(client.session_git("s1", unstage).is_ok());
    assert_eq!(
        client
            .session_git("s1", diff("0".repeat(40)))
            .unwrap_err()
            .kind,
        ErrorKind::InvalidOption
    );
    assert_eq!(
        client
            .session_git("../s1", SessionGitAction::Status)
            .unwrap_err()
            .kind,
        ErrorKind::InvalidOption
    );
}

#[test]
fn late_and_unsolicited_workspace_replies_never_reach_streams() {
    let client = fake_harness(|frame, writer| {
        if matches!(
            frame.request,
            ApiRequest::SessionGit { .. }
                | ApiRequest::SessionGitHead { .. }
                | ApiRequest::ProjectMcp { .. }
                | ApiRequest::ReplaceSessionFile { .. }
                | ApiRequest::ReadFile { .. }
        ) {
            reply(
                frame,
                ApiEvent::Error {
                    code: jcode_harness_api::ErrorCode::InvalidRequest,
                    message: "late workspace error".into(),
                },
                writer,
            );
            return;
        }
        let late = ClientFrame::new(frame.id + 100, ApiRequest::Ping);
        for event in [
            ApiEvent::ProjectMcp {
                session_id: "private".into(),
                catalog: jcode_harness_api::project_mcp::Catalog {
                    servers: Vec::new(),
                    notice: Some("private catalog".into()),
                    preview: None,
                },
            },
            ApiEvent::SessionGitHead {
                session_id: "private".into(),
                branch: Some("feature/private".into()),
                head: "d".repeat(40),
            },
            ApiEvent::SessionGit {
                session_id: "private".into(),
                result: SessionGitResult::Diff {
                    patch: "private patch".into(),
                    head: "d".repeat(40),
                },
            },
        ] {
            push(event.clone(), writer);
            reply(&late, event, writer);
        }
        push(
            ApiEvent::PeerUserMessage {
                session_id: "other".into(),
                content: "barrier".into(),
            },
            writer,
        );
        reply(frame, ApiEvent::Pong, writer);
    });
    let streams = [client.events(None), client.events(Some("other"))];
    // No pending waiter, just like after request timeout. Use the client's
    // real ID allocator, and wait on the ping barrier before checking events.
    client
        .notify(ApiRequest::ProjectMcp {
            session_id: "private".into(),
            action: jcode_harness_api::project_mcp::Action::List,
        })
        .unwrap();
    client
        .notify(ApiRequest::SessionGitHead {
            session_id: "private".into(),
        })
        .unwrap();
    client
        .notify(ApiRequest::SessionGit {
            session_id: "private".into(),
            action: SessionGitAction::Status,
        })
        .unwrap();
    client
        .notify(ApiRequest::ReplaceSessionFile {
            session_id: "private".into(),
            path: "report.md".into(),
            expected_sha256: "a".repeat(64),
            content: Some("updated".into()),
        })
        .unwrap();
    client
        .notify(ApiRequest::ReadFile {
            session_id: "private".into(),
            path: "report.md".into(),
            max_bytes: None,
        })
        .unwrap();
    client.ping().unwrap();
    for events in streams {
        assert!(matches!(events.next_timeout(Duration::from_secs(1)),
            Some(ApiEvent::PeerUserMessage {content, ..}) if content == "barrier"
        ));
        assert!(events.next_timeout(Duration::ZERO).is_none());
    }
}
