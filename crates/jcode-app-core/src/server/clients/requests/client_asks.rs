//! Asks an attached client puts in front of a person, with no model turn.
//!
//! An automation driving a session over the Harness API (a review hub, a
//! deploy bot) sometimes needs a person's decision in that session. It must
//! not write a prompt in the user's name so the agent relays the question:
//! that runs a model turn only to ask, shows a "You" message nobody wrote, and
//! parks the answer inside a tool call. Instead the client opens the ask
//! here. It goes through the same pending ask registry as the agent's `ask`
//! tool ([`crate::tool::interactive`]), so every attached client (local and
//! paired Desktop, TUI) shows the same card and answers sync.
//!
//! When a person answers, the record ([`AskRecord`] with `opened_by`) is
//! stored in the transcript as a context message the model reads on its next
//! turn, then `client_ask_resolved` is pushed to every client of the session.
//! A client that was away finds the open asks and the stored records with
//! `client_ask_list`.

use super::SessionAgents;
use crate::protocol::{AskOpener, AskRecord, ClientAskResolution, Request, ServerEvent};
use crate::tool::interactive::{self, AnswerRx, AskFailure};
use tokio::sync::mpsc::UnboundedSender;

type EventTx = UnboundedSender<ServerEvent>;

const WITHDRAW_REASON_MAX: usize = 1000;

fn reply(tx: &EventTx, event: ServerEvent) {
    if tx.send(event).is_err() {
        crate::logging::debug("client ask: the requesting client went away before the reply");
    }
}

fn error(tx: &EventTx, id: u64, message: impl std::fmt::Display) {
    reply(
        tx,
        ServerEvent::Error {
            id,
            message: message.to_string(),
            retry_after_secs: None,
        },
    );
}

/// Serve one `client_ask_*` request for the connection attached to
/// `session_id`.
pub(super) async fn handle(
    request: Request,
    session_id: &str,
    sessions: &SessionAgents,
    tx: &EventTx,
) {
    match request {
        Request::ClientAskOpen {
            id,
            opened_by,
            questions,
            body,
        } => {
            let body = match body.map(crate::tool::compile_ask_body).transpose() {
                Ok(body) => body,
                Err(cause) => return error(tx, id, format!("invalid ask body: {cause:#}")),
            };
            match interactive::open_client(session_id, opened_by.clone(), questions, body).await {
                Ok(opened) => {
                    reply(
                        tx,
                        ServerEvent::ClientAskState {
                            id,
                            request_id: opened.request_id.clone(),
                            revision: opened.revision,
                            created: opened.answer.is_some(),
                        },
                    );
                    if let Some(answer) = opened.answer {
                        tokio::spawn(follow(
                            std::sync::Arc::clone(sessions),
                            session_id.to_owned(),
                            opened.request_id,
                            opened_by,
                            answer,
                        ));
                    }
                }
                Err(cause) => error(tx, id, cause),
            }
        }
        Request::ClientAskUpdate {
            id,
            request_id,
            questions,
            body,
            clear_body,
        } => {
            if clear_body && body.is_some() {
                return error(tx, id, "use body or clear_body, not both");
            }
            if questions.is_none() && body.is_none() && !clear_body {
                return error(tx, id, "update needs questions, body, or clear_body");
            }
            let body = if clear_body {
                Some(None)
            } else {
                match body.map(crate::tool::compile_ask_body).transpose() {
                    Ok(body) => body.map(Some),
                    Err(cause) => return error(tx, id, format!("invalid ask body: {cause:#}")),
                }
            };
            match interactive::update_client(session_id, &request_id, questions, body) {
                Ok(revision) => reply(
                    tx,
                    ServerEvent::ClientAskState {
                        id,
                        request_id,
                        revision,
                        created: false,
                    },
                ),
                Err(cause) => error(tx, id, cause),
            }
        }
        Request::ClientAskWithdraw {
            id,
            request_id,
            reason,
        } => {
            let reason = reason.trim();
            if reason.is_empty() || reason.len() > WITHDRAW_REASON_MAX {
                return error(tx, id, "withdraw needs a reason of 1 to 1000 bytes");
            }
            match interactive::withdraw_client(session_id, &request_id, reason.to_owned()) {
                Ok(()) => reply(tx, ServerEvent::Done { id }),
                Err(cause) => error(tx, id, cause),
            }
        }
        Request::ClientAskList { id } => {
            let open = interactive::list_client(session_id);
            let session = session_id.to_owned();
            let resolved = tokio::task::spawn_blocking(move || stored_records(&session))
                .await
                .unwrap_or_default();
            reply(tx, ServerEvent::ClientAsks { id, open, resolved });
        }
        _ => {}
    }
}

/// The client-ask records in the stored transcript, oldest first. A session
/// never saved has none.
fn stored_records(session_id: &str) -> Vec<AskRecord> {
    let Ok(session) = crate::session::Session::load(session_id) else {
        return Vec::new();
    };
    session
        .iter_messages()
        .filter_map(|message| message.ask.as_deref())
        .filter(|record| record.opened_by.is_some())
        .cloned()
        .collect()
}

/// Wait for a person (or the ask's end), store the record, then tell the
/// session's clients.
async fn follow(
    sessions: SessionAgents,
    session_id: String,
    request_id: String,
    opened_by: AskOpener,
    answer: AnswerRx,
) {
    let resolution = match answer.await {
        Ok(Ok(answered)) => {
            let record = AskRecord::opened_by_client(
                answered.questions,
                answered.response,
                opened_by.clone(),
                answered.by,
            );
            if let Err(cause) = store(&sessions, &session_id, record.clone()).await {
                crate::logging::error(&format!(
                    "client ask {request_id}: the answer was not stored in {session_id}: {cause:#}"
                ));
            }
            ClientAskResolution::Answered {
                record: Box::new(record),
            }
        }
        Ok(Err(AskFailure::WithdrawnWithReason(reason))) => {
            ClientAskResolution::Withdrawn { reason }
        }
        Ok(Err(other)) => ClientAskResolution::Withdrawn {
            reason: other.to_string(),
        },
        // The registry dropped the entry without an answer: its session stopped.
        Err(_) => ClientAskResolution::SessionGone,
    };
    interactive::tell_session(
        &session_id,
        &ServerEvent::ClientAskResolved {
            session_id: session_id.clone(),
            request_id,
            opened_by,
            resolution,
        },
    );
}

/// Append the record to the live session, after any running turn, or to the
/// stored one when no runtime holds it.
async fn store(
    sessions: &SessionAgents,
    session_id: &str,
    record: AskRecord,
) -> anyhow::Result<()> {
    let slot = sessions.reserve(session_id).await;
    if let Some(agent) = slot.existing().await {
        drop(slot);
        return agent.lock().await.append_client_ask_record(record);
    }
    slot.ensure_vacant()?;
    let mut session = crate::session::Session::load(session_id)?;
    session.add_client_ask_record(record);
    session.save()
}
