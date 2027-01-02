use super::{ApiRequest, JcodeClient, Result};
use jcode_harness_api::{AskResponse, AttachedReply, ReplyAttachment};

impl JcodeClient {
    /// Submit one current decision. Files are numbered from 1 per target as `[#file N]`.
    /// Requires `reply_attachments_v1` unless the file list is empty.
    pub fn respond_to_ask_with_attachments(
        &self,
        session_id: &str,
        request_id: &str,
        response: AskResponse,
        attachments: Vec<ReplyAttachment>,
    ) -> Result<()> {
        if attachments.is_empty() {
            return self.respond_to_ask(session_id, request_id, response);
        }
        self.request_ok(ApiRequest::ReplyWithAttachments {
            session_id: session_id.to_owned(),
            reply: Box::new(AttachedReply::Ask {
                request_id: request_id.to_owned(),
                response,
            }),
            attachments,
        })
        .map(drop)
        .map_err(crate::errors::classify_ask_response_error)
    }

    /// Submit files only on a button press in the current revision of this session's applet.
    /// Files use the same per-field `[#file N]` markers as decision replies.
    #[allow(clippy::too_many_arguments)]
    pub fn applet_action_with_attachments(
        &self,
        session_id: &str,
        instance: &str,
        revision: u64,
        action: jcode_applet_types::Action,
        state: serde_json::Value,
        source_key: Option<String>,
        attachments: Vec<ReplyAttachment>,
    ) -> Result<()> {
        if attachments.is_empty() {
            return self.applet_action(session_id, instance, action, state, source_key);
        }
        self.request_ok(ApiRequest::ReplyWithAttachments {
            session_id: session_id.to_owned(),
            reply: Box::new(AttachedReply::Applet {
                instance: instance.to_owned(),
                revision,
                action,
                state,
                source_key,
            }),
            attachments,
        })
        .map(drop)
    }
}
