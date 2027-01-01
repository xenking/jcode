use serde::{Deserialize, Serialize};
use std::fmt;

/// Read the attached checkout's branch and HEAD without worktree or index status.
pub const SESSION_GIT_HEAD: &str = "session_git_head_v1";
/// Status and diffs under a session-bound view grant.
pub const SESSION_GIT_VIEW: &str = "session_git_view_v1";
/// Single-path index updates, in addition to the view grant.
pub const SESSION_GIT_INDEX: &str = "session_git_index_v1";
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

/// A literal worktree-relative name. Only an all-tree Diff may omit the path.
pub fn valid_session_git_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && !matches!(path.as_bytes(), [drive, b':', b'/', ..] if drive.is_ascii_alphabetic())
        && path.split('/').all(|part| {
            part.len() <= 255
                && !matches!(part, "" | "." | "..")
                && !part.eq_ignore_ascii_case(".git")
        })
}

/// Porcelain v1 XY with renames disabled and unmerged entries excluded.
pub fn valid_session_git_status(status: &str) -> bool {
    match status.as_bytes() {
        b"??" => true,
        b"  " | b"DD" => false,
        [x, y] => b" MADT".contains(x) && b" MDT".contains(y),
        _ => false,
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionGitAction {
    #[serde(deserialize_with = "empty_status")]
    Status,
    Diff {
        /// An empty string selects all changes on this side of the index.
        path: String,
        staged: bool,
        expected_head: String,
    },
    Stage {
        path: String,
        status: String,
        expected_head: String,
    },
    Unstage {
        path: String,
        status: String,
        expected_head: String,
    },
}

// Serde's internally tagged unit visitor otherwise consumes unknown fields.
fn empty_status<'de, D: serde::Deserializer<'de>>(data: D) -> Result<(), D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Fields {}
    Fields::deserialize(data).map(|_| ())
}

impl SessionGitAction {
    pub fn mutates_index(&self) -> bool {
        matches!(self, Self::Stage { .. } | Self::Unstage { .. })
    }

    pub fn is_valid(&self) -> bool {
        match self {
            Self::Status => true,
            Self::Diff {
                path,
                expected_head,
                ..
            } => {
                valid_session_head(None, expected_head)
                    && (path.is_empty() || valid_session_git_path(path))
            }
            Self::Stage {
                path,
                status,
                expected_head,
            }
            | Self::Unstage {
                path,
                status,
                expected_head,
            } => {
                valid_session_head(None, expected_head)
                    && valid_session_git_path(path)
                    && valid_session_git_status(status)
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGitChange {
    pub path: String,
    pub status: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionGitResult {
    Status {
        #[serde(deserialize_with = "Deserialize::deserialize")]
        branch: Option<String>,
        head: String,
        changes: Vec<SessionGitChange>,
        /// Unsupported entries not included in the visible change list.
        #[serde(default)]
        omitted: usize,
    },
    Diff {
        patch: String,
        head: String,
    },
}

impl SessionGitResult {
    /// Index mutations return a fresh status on the same HEAD.
    pub fn matches_action(&self, action: &SessionGitAction) -> bool {
        const MAX_BYTES: usize = 1024 * 1024;
        match self {
            Self::Status {
                branch,
                head,
                changes,
                omitted,
            } => {
                let expected = match action {
                    SessionGitAction::Status => head,
                    SessionGitAction::Stage { expected_head, .. }
                    | SessionGitAction::Unstage { expected_head, .. } => expected_head,
                    SessionGitAction::Diff { .. } => return false,
                };
                head == expected
                    && valid_session_head(branch.as_deref(), head)
                    && changes.len().saturating_add(*omitted) <= 4096
                    && changes.iter().all(|c| {
                        valid_session_git_path(&c.path) && valid_session_git_status(&c.status)
                    })
                    && changes.iter().map(|c| c.path.len() + 4).sum::<usize>() <= MAX_BYTES
            }
            Self::Diff { patch, head } => {
                matches!(action, SessionGitAction::Diff {expected_head, ..} if head == expected_head)
                    && valid_session_head(None, head)
                    && patch.len() <= MAX_BYTES
                    && !patch.contains('\0')
            }
        }
    }
}

impl fmt::Debug for SessionGitAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Status => "Status",
            Self::Diff { .. } => "Diff(..)",
            Self::Stage { .. } => "Stage(..)",
            Self::Unstage { .. } => "Unstage(..)",
        })
    }
}

impl fmt::Debug for SessionGitChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionGitChange(..)")
    }
}

impl fmt::Debug for SessionGitResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status { changes, .. } => f
                .debug_struct("Status")
                .field("count", &changes.len())
                .finish_non_exhaustive(),
            Self::Diff { patch, .. } => f
                .debug_struct("Diff")
                .field("bytes", &patch.len())
                .finish_non_exhaustive(),
        }
    }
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
    fn session_git_only_uses_literal_workspace_paths_and_supported_xy() {
        for path in ["--new", ".github/CI", "a b/café.rs", ":(glob)*", "dir/[x]"] {
            assert!(valid_session_git_path(path));
        }
        for path in [
            "",
            "..",
            "/tmp",
            "a/../b",
            "./a",
            "a//b",
            "src/",
            ".GiT/config",
            "a/.git/b",
            "a\\b",
            "C:/x",
            "line\n",
            "a\0b",
            &"é".repeat(128),
        ] {
            assert!(!valid_session_git_path(path));
        }
        for status in ["??", "A ", " M", "D ", "AM", "MT", "AD", "TD"] {
            assert!(valid_session_git_status(status));
        }
        for status in [
            "", "M", "M  ", "!!", "UU", "DD", "AA", "  ", "A?", "R ", "U ",
        ] {
            assert!(!valid_session_git_status(status));
        }
    }

    #[test]
    fn session_git_roundtrips_and_redacts_payloads() {
        use crate::{ApiEvent, ApiRequest, ClientFrame, ServerFrame};
        for action in [
            SessionGitAction::Status,
            SessionGitAction::Diff {
                path: String::new(),
                staged: false,
                expected_head: "1".repeat(40),
            },
            SessionGitAction::Stage {
                path: "private-file".into(),
                status: "??".into(),
                expected_head: "1".repeat(40),
            },
            SessionGitAction::Unstage {
                path: "private-file".into(),
                status: "A ".into(),
                expected_head: "1".repeat(40),
            },
        ] {
            assert!(action.is_valid());
            let frame = ClientFrame::new(
                1,
                ApiRequest::SessionGit {
                    session_id: "private-session".into(),
                    action,
                },
            );
            let wire = serde_json::to_value(&frame).unwrap();
            assert_eq!(wire["req"], "session_git");
            assert_eq!(
                serde_json::from_value::<ClientFrame>(wire.clone()).unwrap(),
                frame
            );
            assert!(!format!("{frame:?}").contains("private"));
            let mut malformed = wire;
            malformed["action"]["unexpected"] = serde_json::json!(true);
            assert!(serde_json::from_value::<ClientFrame>(malformed).is_err());
        }
        for result in [
            SessionGitResult::Status {
                branch: Some("private-branch".into()),
                head: "1".repeat(40),
                omitted: 0,
                changes: vec![SessionGitChange {
                    path: "private-file".into(),
                    status: "??".into(),
                }],
            },
            SessionGitResult::Diff {
                head: "1".repeat(40),
                patch: "private-patch".into(),
            },
        ] {
            let frame = ServerFrame::event(ApiEvent::SessionGit {
                session_id: "s1".into(),
                result,
            });
            let wire = serde_json::to_value(&frame).unwrap();
            assert_eq!(wire["ev"], "session_git");
            assert_eq!(serde_json::from_value::<ServerFrame>(wire).unwrap(), frame);
            assert!(!format!("{frame:?}").contains("private"));
        }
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
