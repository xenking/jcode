//! Cards raised by a remote seat on R: shown only to R's local owner UI,
//! across every attached session, and answerable only there.

use super::*;
#[cfg(target_os = "macos")]
use crate::server::harness_listener::federation as fed;

static RESTORED_BRIDGES: std::sync::Mutex<Vec<(String, u64)>> = std::sync::Mutex::new(Vec::new());

/// Tells a client that an ask it was shown no longer takes its answer.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct AskClosedNotice {
    pub(crate) request_id: String,
    pub(crate) closure: AskClosure,
}

pub(super) struct RemoteCard {
    pub(super) label: String,
    pub(super) status: Option<String>,
    /// Owner-UI sessions on R that may show this card.
    pub(super) sessions: Vec<String>,
}

impl RemoteCard {
    /// A hidden local entry on W for an approval whose card lives on R.
    pub(super) fn hidden() -> Self {
        Self {
            label: "remote".into(),
            status: None,
            sessions: Vec::new(),
        }
    }
}

/// Every live owner-UI client on this daemon is a target for a remote card.
pub(super) fn reachable(state: &State, pending: &Pending) -> Option<(String, Vec<Target>)> {
    let sessions = &pending.remote.as_ref()?.sessions;
    let mut session = None;
    let mut targets = Vec::new();
    for sid in sessions {
        for client in state.clients.get(sid).into_iter().flatten() {
            if client.live() && client.owner_ui {
                session.get_or_insert_with(|| sid.clone());
                targets.push((Some(client.id), client.target.clone()));
            }
        }
    }
    session.map(|session| (session, targets))
}

pub(super) fn questions(pending: &Pending) -> Vec<AskQuestion> {
    let mut questions = pending.questions.clone();
    if let Some(status) = pending
        .remote
        .as_ref()
        .and_then(|remote| remote.status.as_ref())
        && let Some(first) = questions.first_mut()
    {
        first.question = format!("{}\n{status}", first.question);
    }
    questions
}

/// A remote card opened on this daemon and the channel its answer resolves.
pub(crate) struct RemoteAsk {
    pub(crate) request_id: String,
    pub(crate) answer: AnswerRx,
}

/// A consent card raised for a bound session goes to the coordinator owner
/// instead of a local client, and withdraws on drop like a local card.
#[cfg(target_os = "macos")]
pub(super) async fn present_approval(
    request: &AskRequest,
) -> Result<Option<Pin<Box<dyn Future<Output = Result<AskResponse, AskFailure>> + Send>>>, AskFailure>
{
    let Some(route) = fed::approval_route_for_ask(&request.requester, request.kind)? else {
        return Ok(None);
    };
    validate_card(request.kind, &request.questions, None)
        .map_err(|error| AskFailure::Invalid(error.to_string()))?;
    let requester = request.requester.clone();
    let call = request.call.clone();
    let questions = request.questions.clone();
    let kind = request.kind;
    let info = spawn_info(&requester).await;
    let worker = worker_name(&requester, info.label.as_deref());
    let chain = request.chain.clone().unwrap_or(info.ancestors);
    let (approval, mapped) = fed::raise_remote_approval(route, kind, questions.clone(), None)?;
    let (entry, answer_rx) = ask::register_remote(
        requester.clone(),
        call.clone(),
        questions,
        None,
        kind,
        worker,
        chain,
        None,
        None,
        false,
        approval,
    )?;
    let answer_rx = answer_rx.ok_or_else(|| {
        AskFailure::Invalid("a blocking ask must register an answer receiver".into())
    })?;
    spawn_remote_bridge(&entry.request_id, entry.generation, mapped);
    Ok(Some(Box::pin(async move {
        ask::wait_for_answer(entry, answer_rx, &requester, &call, None, false)
            .await
            .map(|answered| answered.response)
    })))
}

pub(crate) async fn open_remote(
    questions: Vec<AskQuestion>,
    kind: AskKind,
    label: String,
    sessions: Vec<String>,
    body: Option<Box<View>>,
) -> Result<RemoteAsk, AskFailure> {
    validate_card(kind, &questions, body.as_deref())
        .map_err(|error| AskFailure::Invalid(error.to_string()))?;
    let generation = NEXT.fetch_add(1, Ordering::Relaxed);
    let request_id = format!("remote-approval-{}", crate::id::new_id("ask"));
    let (answer_tx, answer_rx) = oneshot::channel();
    let mut state = state();
    state.pending.insert(
        request_id.clone(),
        Pending {
            generation,
            request_id: request_id.clone(),
            call: "federation-approval".into(),
            requester: format!("remote:{label}"),
            chain: Vec::new(),
            worker: "remote seat".into(),
            questions,
            revision: 0,
            body,
            kind,
            direct: None,
            presented_to: None,
            ever_presented: false,
            shown_on: Vec::new(),
            deferred: false,
            answer: answer_tx,
            context_reply: None,
            mcp_scope: None,
            closed: CancellationToken::new(),
            owner_wait: None,
            opener: None,
            remote: Some(RemoteCard {
                label,
                status: None,
                sessions,
            }),
        },
    );
    present(&mut state, &request_id);
    Ok(RemoteAsk {
        request_id,
        answer: answer_rx,
    })
}

/// Close a remote card without an owner answer and tell every client showing
/// it why. Returns whether the card was still pending.
pub(crate) fn withdraw_remote(request_id: &str, reason: &str) -> bool {
    let mut state = state();
    if !state
        .pending
        .get(request_id)
        .is_some_and(|pending| pending.remote.is_some())
    {
        return false;
    }
    let Some(pending) = state.pending.remove(request_id) else {
        return false;
    };
    let closure = AskClosure::Withdrawn {
        reason: reason.to_owned(),
    };
    announce_closed(&state, &pending, &closure, None);
    pending.closed.cancel();
    pending.complete(
        Err(AskFailure::WithdrawnWithReason(reason.to_owned())),
        "the owner UI",
    );
    state.deferred.remove(request_id);
    true
}

/// Update the seat reachability line of a pending remote card and resend it to
/// the clients that show it.
pub(crate) fn set_remote_status(request_id: &str, status: Option<String>) -> bool {
    let mut state = state();
    let Some(pending) = state.pending.get_mut(request_id) else {
        return false;
    };
    let Some(remote) = pending.remote.as_mut() else {
        return false;
    };
    if remote.status == status {
        return true;
    }
    remote.status = status;
    pending.revision += 1;
    let shown = pending.shown_on.clone();
    let session = pending.presented_to.clone().unwrap_or_else(String::new);
    if shown.is_empty() {
        present(&mut state, request_id);
        return true;
    }
    for id in shown {
        let Some(events) = client_by_id(&state, id).and_then(|client| client.events.as_ref())
        else {
            continue;
        };
        if let Some(pending) = state.pending.get(request_id)
            && events.send(pending.snapshot(&session)).is_err()
        {
            crate::logging::debug("remote approval status update found no live client");
        }
    }
    true
}

/// How a card names a worker: its spawn label, else its generated name.
pub(crate) fn worker_name(session_id: &str, label: Option<&str>) -> String {
    label
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .or_else(|| crate::id::extract_session_name(session_id))
        .unwrap_or(session_id)
        .to_owned()
}

pub(super) fn kind_of(state: &State, request_id: &str) -> Option<AskKind> {
    state.pending.get(request_id).map(|pending| pending.kind)
}

pub(super) fn has_pending(state: &State, session_id: &str) -> bool {
    state.pending.values().any(|pending| {
        pending.requester == session_id || pending.presented_to.as_deref() == Some(session_id)
    })
}

/// A remote owner answer travels in one federation decision frame. Reject
/// answers whose serialized response leaves less than the frame headroom, so
/// the answer stays on the card instead of queuing an undeliverable decision.
pub(super) fn check_response_size(
    is_remote: bool,
    response: &crate::protocol::AskResponse,
) -> Result<(), crate::protocol::AskAnswerRejection> {
    if !is_remote {
        return Ok(());
    }
    const MAX_REMOTE_RESPONSE_BYTES: usize = 900 * 1024;
    let too_large = match serde_json::to_vec(response) {
        Ok(bytes) => bytes.len() > MAX_REMOTE_RESPONSE_BYTES,
        Err(_) => true,
    };
    if too_large {
        return Err(crate::protocol::AskAnswerRejection::FieldInvalid {
            field_id: "answer".into(),
            message:
                "This answer is too large to send to the remote seat; shorten it or remove images."
                    .into(),
        });
    }
    Ok(())
}

/// The newest live client of `session_id`, for requests that are not asks.
pub(super) fn sender(state: &State, session_id: &str) -> Option<ClientTx> {
    state
        .clients
        .get(session_id)?
        .iter()
        .rev()
        .find(|client| client.live())
        .map(|client| client.target.clone())
}

/// Queue a withdrawal for a remote request ID (blocking or deferred).
pub(super) fn withdraw_request(request_id: &str, reason: &str) {
    let rest = request_id
        .strip_prefix("remote-deferred-")
        .or_else(|| request_id.strip_prefix("remote-blocking-"));
    if let Some(rest) = rest
        && let Ok(op) = rest.parse::<jcode_federation_types::OpId>()
        && let Err(error) = crate::server::harness_listener::federation::withdraw_remote_approval(
            jcode_federation_types::approval::ApprovalId(op),
            reason,
        )
    {
        crate::logging::debug(&format!("remote approval withdrawal failed: {error:#}"));
    }
}

/// Withdraw a remote deferred card when its waiting future is cancelled.
pub(super) fn withdraw_deferred_on_drop(request_id: &str) {
    let rest = request_id
        .strip_prefix("remote-deferred-")
        .or_else(|| request_id.strip_prefix("remote-blocking-"));
    if let Some(rest) = rest
        && let Ok(op) = rest.parse::<jcode_federation_types::OpId>()
        && let Err(error) = crate::server::harness_listener::federation::withdraw_remote_approval(
            jcode_federation_types::approval::ApprovalId(op),
            "the asking call was cancelled",
        )
    {
        crate::logging::debug(&format!("remote approval withdrawal failed: {error:#}"));
    }
}

/// Withdraw a remote card that a newly saved grant resolved locally.
pub(super) fn withdraw_covered(request_id: &str) {
    let rest = request_id
        .strip_prefix("remote-deferred-")
        .or_else(|| request_id.strip_prefix("remote-blocking-"));
    if let Some(rest) = rest
        && let Ok(op) = rest.parse::<jcode_federation_types::OpId>()
        && let Err(error) = crate::server::harness_listener::federation::withdraw_remote_approval(
            jcode_federation_types::approval::ApprovalId(op),
            "covered by a saved grant",
        )
    {
        crate::logging::debug(&format!(
            "remote approval covered withdrawal failed: {error:#}"
        ));
    }
}

/// Take remote deferred asks owned by `session_id` so the caller can withdraw
/// their cards after releasing the interactive state lock.
pub(super) fn take_remote_deferred(state: &mut State, session_id: &str) -> Vec<String> {
    state
        .deferred
        .iter()
        .filter(|(_, deferred)| deferred.requester == session_id && deferred.remote)
        .map(|(id, _)| id.clone())
        .collect()
}

pub(super) fn withdraw_remote_cards(ids: Vec<String>) {
    for id in ids {
        withdraw_deferred_on_drop(&id);
    }
}

pub(super) fn spawn_remote_bridge(
    request_id: &str,
    generation: u64,
    mapped: oneshot::Receiver<Result<AskResponse, AskFailure>>,
) {
    let request_id = request_id.to_owned();
    tokio::spawn(async move {
        let result = match mapped.await {
            Ok(result) => result,
            Err(_) => Err(AskFailure::Withdrawn),
        };
        let mut last_error = None;
        for attempt in 0..30 {
            match complete_remote_pending(&request_id, generation, &result) {
                Ok(()) => return,
                Err(error) => {
                    last_error = Some(format!("{error:?}"));
                    if attempt == 0 || attempt == 29 {
                        crate::logging::warn(&format!(
                            "remote approval answer completion retried: {error:?}"
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
        fail_remote_pending(
            &request_id,
            generation,
            format!(
                "the answer could not be stored: {}",
                last_error.unwrap_or_else(|| "unknown error".into())
            ),
        );
    });
}

/// Remember a restored remote card until federation startup has opened its
/// approvals instance.
pub(super) fn queue_restored_bridge(request_id: String, generation: u64) {
    RESTORED_BRIDGES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((request_id, generation));
}

/// Hook up bridges for restored remote cards after federation initialization.
pub(crate) fn reconnect_restored_bridges() {
    let pending = std::mem::take(
        &mut *RESTORED_BRIDGES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    for (request_id, generation) in pending {
        match crate::server::harness_listener::federation::restored_remote_approval(&request_id) {
            Some(mapped) => spawn_remote_bridge(&request_id, generation, mapped),
            None => crate::logging::warn(&format!(
                "restored remote approval {request_id} has no federation bridge"
            )),
        }
    }
}

pub(super) fn complete_remote_pending(
    request_id: &str,
    generation: u64,
    result: &Result<AskResponse, AskFailure>,
) -> Result<(), crate::protocol::AskAnswerRejection> {
    let mut state = state();
    let Some(pending) = state
        .pending
        .get(request_id)
        .filter(|pending| pending.generation == generation)
    else {
        return Ok(());
    };
    let response = match result {
        Ok(response) => match pending.validate_reply(response.clone()) {
            Ok(response) => Ok(response),
            Err(error) => Err(AskFailure::Invalid(format!("{error:?}"))),
        },
        Err(error) => Err(error.clone()),
    };
    finish_answer(&mut state, request_id, response, Answerer::Client(None))
}

fn fail_remote_pending(request_id: &str, generation: u64, reason: String) {
    let mut state = state();
    let Some(pending) = state
        .pending
        .remove(request_id)
        .filter(|pending| pending.generation == generation)
    else {
        return;
    };
    if let Some(parked) = state.parked.get_mut(request_id) {
        parked.record(&pending, Err(AskFailure::Invalid(reason.clone())), "", None);
    }
    pending.closed.cancel();
    pending.complete(Err(AskFailure::Invalid(reason)), "");
}

/// Test helper: drop remote cards/// Test helper: drop remote cards so a restarted coordinator test starts from
/// an empty in-process UI, as a new process would.
#[cfg(test)]
pub(crate) fn clear_remote_cards_for_test(owner_session: &str) {
    let mut state = state();
    let ids: Vec<String> = state
        .pending
        .iter()
        .filter(|(_, pending)| {
            pending.remote.as_ref().is_some_and(|remote| {
                remote
                    .sessions
                    .iter()
                    .any(|session| session == owner_session)
            })
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in ids {
        if let Some(pending) = state.pending.remove(&id) {
            pending.closed.cancel();
        }
    }
}

/// How other clients name a client that answered, from the name it connected
/// with (`jcode-desktop-remote/1.2.0`, `jcode-tui`, ...).
pub(crate) fn client_label(client_name: Option<&str>) -> String {
    let Some(name) = client_name.map(|name| name.split('/').next().unwrap_or(name)) else {
        return "another client".to_owned();
    };
    match name {
        "jcode-desktop-remote" | "jcode-desktop-paired" => {
            "Jcode Desktop on a remote machine".to_owned()
        }
        name if name.starts_with("jcode-desktop") => "Jcode Desktop on the host machine".to_owned(),
        "jcode-tui" => "the terminal".to_owned(),
        "" => "another client".to_owned(),
        name => format!("client {name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_remote_answer_is_rejected_before_closing_the_card() {
        let answer = crate::protocol::AskResponse {
            answers: Some(vec![crate::protocol::AskAnswer {
                other: Some("x".repeat(901 * 1024)),
                ..Default::default()
            }]),
            ..Default::default()
        };
        assert!(check_response_size(true, &answer).is_err());
        assert!(check_response_size(false, &answer).is_ok());
        let small = crate::protocol::AskResponse::default();
        assert!(check_response_size(true, &small).is_ok());
    }
}
