/// Read the attached checkout's branch and HEAD without worktree or index status.
pub const SESSION_GIT_HEAD: &str = "session_git_head_v1";
/// Probe or replace an existing UTF-8 file in the explicitly granted session.
pub const SESSION_FILE_REPLACE: &str = "session_file_replace_v1";

/// Branches carried by `session_git_head_v1` are bounded ASCII local ref names.
pub fn valid_session_branch(name: &str) -> bool {
    name.len() <= 240
        && !name.starts_with('-')
        && !name.contains("..")
        && name.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with('.')
                && !part.ends_with(".lock")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

/// Require a nonzero Git object ID and a valid branch or a detached HEAD.
pub fn valid_session_head(branch: Option<&str>, head: &str) -> bool {
    matches!(head.len(), 40 | 64)
        && head.bytes().all(|b| b.is_ascii_hexdigit())
        && head.bytes().any(|b| b != b'0')
        && branch.is_none_or(valid_session_branch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_git_head_ref_names_and_ids() {
        let oid = "1".repeat(40);
        assert!(valid_session_head(Some("feature/draft-1.0"), &oid));
        assert!(valid_session_head(None, &"a".repeat(64)));
        for name in [
            "",
            "/tmp",
            ".git",
            "a/../b",
            "a//b",
            "a.",
            "HEAD.lock",
            "ref\n",
        ] {
            assert!(!valid_session_head(Some(name), &oid));
        }
        for head in ["0".repeat(40), "g".repeat(40), "1".repeat(39)] {
            assert!(!valid_session_head(None, &head));
        }
    }

    #[test]
    fn session_edit_debug_does_not_disclose_source_or_digests() {
        let request = crate::ApiRequest::ReplaceSessionFile {
            session_id: "private-session".into(),
            path: "private/path".into(),
            expected_sha256: "private-digest".into(),
            content: Some("private-code".into()),
        };
        assert!(!format!("{request:?}").contains("private"));
    }

    #[test]
    fn session_workspace_requests_roundtrip() {
        use crate::{ApiRequest, ClientFrame};

        for req in [
            ApiRequest::SessionGitHead {
                session_id: "s1".into(),
            },
            ApiRequest::ReplaceSessionFile {
                session_id: "s1".into(),
                path: "src/a".into(),
                expected_sha256: "a".repeat(64),
                content: Some("new".into()),
            },
        ] {
            let frame = ClientFrame::new(1, req);
            let json = serde_json::to_string(&frame).unwrap();
            let back: ClientFrame = serde_json::from_str(&json).unwrap();
            assert_eq!(frame, back);
        }
    }
}
