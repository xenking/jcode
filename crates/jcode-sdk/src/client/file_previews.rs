use super::{ApiEvent, ApiRequest, Error, ErrorKind, FileContent, JcodeClient, Result, unexpected};
use jcode_harness_api::{SESSION_GIT_INDEX, SESSION_GIT_VIEW, SessionGitAction, SessionGitResult};

impl JcodeClient {
    /// Read the attached session's branch (None when detached) and HEAD.
    /// The index and worktree have not been inspected.
    pub fn session_git_head(&self, session_id: &str) -> Result<(Option<String>, String)> {
        if !self.supports(jcode_harness_api::SESSION_GIT_HEAD) {
            return Err(crate::Error::new(
                crate::ErrorKind::UnsupportedCapability,
                "Session Git metadata is unavailable",
            ));
        }
        match self
            .request_ok(ApiRequest::SessionGitHead {
                session_id: session_id.to_owned(),
            })?
            .event
        {
            ApiEvent::SessionGitHead {
                session_id: id,
                branch,
                head,
            } if id == session_id
                && jcode_harness_api::valid_session_head(branch.as_deref(), &head) =>
            {
                Ok((branch, head))
            }
            _ => Err(Error::new(
                ErrorKind::UnexpectedReply,
                "Invalid session Git HEAD reply",
            )),
        }
    }

    /// Inspect the attached worktree or stage/unstage one literal path.
    /// Re-read status before retrying a mutation after a lost acknowledgement.
    pub fn session_git(
        &self,
        session_id: &str,
        action: SessionGitAction,
    ) -> Result<SessionGitResult> {
        if !self.supports(SESSION_GIT_VIEW)
            || (action.mutates_index() && !self.supports(SESSION_GIT_INDEX))
        {
            return Err(Error::new(
                ErrorKind::UnsupportedCapability,
                "Session Git action is unavailable",
            ));
        }
        if !jcode_todo_policy::store::is_safe_session_id(session_id) || !action.is_valid() {
            return Err(Error::new(
                ErrorKind::InvalidOption,
                "Invalid session Git request",
            ));
        }
        let frame = self.request_ok(ApiRequest::SessionGit {
            session_id: session_id.to_owned(),
            action: action.clone(),
        })?;
        match frame.event {
            ApiEvent::SessionGit {
                session_id: id,
                result,
            } if id == session_id && result.matches_action(&action) => Ok(result),
            _ => Err(Error::new(
                ErrorKind::UnexpectedReply,
                "Invalid session Git reply",
            )),
        }
    }

    /// Verify the attachment, edit grant and digest of an existing file.
    /// Only Some(content) writes a replacement and then acknowledges the rename.
    /// A transport failure does not permit an automatic retry. Read again first.
    pub fn replace_session_file(
        &self,
        session_id: &str,
        path: &str,
        expected_sha256: &str,
        content: Option<String>,
    ) -> Result<()> {
        if !self.supports(jcode_harness_api::SESSION_FILE_REPLACE) {
            return Err(crate::Error::new(
                crate::ErrorKind::UnsupportedCapability,
                "Session file editing is not enabled",
            ));
        }
        match self
            .request_ok(ApiRequest::ReplaceSessionFile {
                session_id: session_id.to_string(),
                path: path.to_string(),
                expected_sha256: expected_sha256.to_string(),
                content,
            })?
            .event
        {
            ApiEvent::Ok => Ok(()),
            other => Err(unexpected("ok", &other)),
        }
    }

    /// Read one UTF-8 file under the session working directory.
    pub fn read_file(
        &self,
        session_id: &str,
        path: &str,
        max_bytes: Option<u64>,
    ) -> Result<FileContent> {
        match self
            .request_ok(ApiRequest::ReadFile {
                session_id: session_id.to_string(),
                path: path.to_string(),
                max_bytes,
            })?
            .event
        {
            ApiEvent::FileContent {
                path,
                content,
                size,
                truncated,
                ..
            } => Ok(FileContent {
                path,
                content,
                size,
                truncated,
            }),
            other => Err(unexpected("file_content", &other)),
        }
    }

    /// Resolve file mentions on the attached session's host.
    pub fn resolve_file_references(
        &self,
        session_id: &str,
        references: Vec<String>,
    ) -> Result<Vec<jcode_harness_api::FileReferenceResolution>> {
        let count = references.len();
        match self
            .request_ok(ApiRequest::ResolveFileReferences {
                session_id: session_id.to_string(),
                references,
            })?
            .event
        {
            ApiEvent::FileReferences {
                session_id: session,
                resolutions,
            } if session == session_id && resolutions.len() == count => Ok(resolutions),
            other => Err(unexpected("file_references", &other)),
        }
    }

    /// Preview a resolved file on the attached session's host.
    pub fn open_file_reference(
        &self,
        session_id: &str,
        path: String,
    ) -> Result<jcode_harness_api::FileReferencePreview> {
        match self
            .request_ok(ApiRequest::OpenFileReference {
                session_id: session_id.to_string(),
                path,
            })?
            .event
        {
            ApiEvent::FileReferenceOpened {
                session_id: session,
                preview,
            } if session == session_id => Ok(preview),
            other => Err(unexpected("file_reference_opened", &other)),
        }
    }
}
