use super::{ApiEvent, ApiRequest, FileContent, JcodeClient, Result, unexpected};

impl JcodeClient {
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
