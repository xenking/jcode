use super::*;
use jcode_harness_api::{SESSION_FILE_REPLACE, SESSION_GIT_HEAD};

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
    assert!(client.session_git_head("other").is_err());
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
