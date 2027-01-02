use super::*;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct AnsweredAsk {
    pub questions: Vec<AskQuestion>,
    pub response: AskResponse,
    /// Where the person answered, as a noun phrase.
    pub by: String,
}

pub(crate) type AnswerRx = oneshot::Receiver<Result<AnsweredAsk, AskFailure>>;

impl Attachment {
    pub(crate) async fn answer_with_attachments(
        &self,
        request_id: &str,
        response: AskResponse,
        attachments: Vec<crate::protocol::ReplyAttachment>,
    ) -> Result<(), AskAnswerRejection> {
        let invalid = || AskAnswerRejection::FieldInvalid {
            field_id: "attachments".into(),
            message: "Check the files and the selected answers.".into(),
        };
        let eligible = |p: &&Pending| {
            p.shown_on.contains(&self.id)
                && p.kind.is_question()
                && p.requester == self.session_id
                && p.remote.is_none()
        };
        let (generation, revision, mut response) = {
            let state = state();
            let pending = state
                .pending
                .get(request_id)
                .filter(eligible)
                .ok_or(AskAnswerRejection::NotPending)?;
            if response.is_declined() {
                return Err(invalid());
            }
            (
                pending.generation,
                pending.revision,
                pending.validate_reply(response)?,
            )
        };
        let mut files = crate::attachment::reply::Files::prepare(&self.session_id, attachments)
            .await
            .map_err(|_| invalid())?;
        let mut state = state();
        let pending = state
            .pending
            .get(request_id)
            .filter(eligible)
            .filter(|p| p.generation == generation)
            .ok_or(AskAnswerRejection::NotPending)?;
        if pending.revision != revision {
            return Err(AskAnswerRejection::RevisionChanged);
        }
        let fields = body_fields(pending.body.as_deref()).map_err(field_rejection)?;
        files
            .apply_to_ask(
                &pending.questions,
                &fields,
                &mut response,
                !pending.deferred && pending.opener.is_none(),
            )
            .map_err(|_| invalid())?;
        finish_answer(
            &mut state,
            request_id,
            Ok(response),
            Answerer::Client(Some(self.id)),
        )?;
        files.commit();
        Ok(())
    }

    pub(crate) fn answer(
        &self,
        request_id: &str,
        response: AskResponse,
    ) -> Result<(), AskAnswerRejection> {
        let mut state = state();
        let pending = state
            .pending
            .get(request_id)
            .filter(|pending| pending.shown_on.contains(&self.id))
            .filter(|pending| pending.remote.is_none() || self.owner_ui)
            .ok_or(AskAnswerRejection::NotPending)?;
        let response = pending.validate_reply(response)?;
        finish_answer(
            &mut state,
            request_id,
            Ok(response),
            Answerer::Client(Some(self.id)),
        )
    }
}
