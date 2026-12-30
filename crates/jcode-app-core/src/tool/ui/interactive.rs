//! Live interactive input, independent of the Agent lock held by a turn: the
//! attached clients, and the one registry of pending asks.
//!
//! A turn may outlive its originating socket. A newly attached client must be
//! able to answer subsequent questions without waiting for that turn's lock.
//!
//! # Asks
//!
//! Everything a person must answer (the `ask` tool, MCP and premium-spawn
//! approvals, cold-wake approval) goes through [`ask`] and lives in one map
//! keyed by ask id, so there is one entry per ask from the moment it is asked
//! until it is answered or its waiter goes away. The entry records who asked and
//! the spawn chain above them. Local worker questions are shown in the root
//! session, not in an attached worker tab. A card stays pending when nobody can
//! see it. Nothing but a person's reply resolves an ask. A caller that cannot
//! wait bounds only the wait for a client.
//!
//! A safe reload checkpoints the turn and transfers its original card to the
//! replayed waiter, rather than transferring the waiter itself.
use super::StdinInputRequest;
use crate::protocol::{
    ApprovalChoice, AskAnswer, AskAnswerRejection, AskClosure, AskKind, AskOpener, AskQuestion,
    AskResponse, ServerEvent,
};
use jcode_applet_types::View;
use jcode_applet_types::form::{self, Field, FieldError};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[path = "interactive/ask.rs"]
mod ask;
use ask::Deferred;
use ask::SavedGrant;
pub(crate) use ask::{
    AnswerRx, AnsweredAsk, MCP_CHECKPOINTABLE, ask_with_body, checkpoint_cards, list_client,
    mcp_replay_probe, open, open_client, pending_for, prepare_question, update, update_client,
    wait, withdraw_ask, withdraw_client,
};
pub(super) use ask::{mcp_decision, prepare_mcp_ask};

#[path = "interactive/desktop.rs"]
mod desktop;
#[path = "interactive/owner_wait.rs"]
mod owner_wait;
pub(crate) use owner_wait::{is_waiting_on_owner, owner_wait_notice, owner_wait_status};
#[path = "interactive/remote.rs"]
mod remote;
pub(crate) use desktop::{applet_homes, has_user_response_client};
#[cfg(test)]
pub(crate) use remote::AskClosedNotice;
#[cfg(test)]
pub(crate) use remote::clear_remote_cards_for_test;
pub(crate) use remote::{
    client_label, open_remote, reconnect_restored_bridges, set_remote_status, withdraw_remote,
};

#[path = "interactive/reload.rs"]
mod reload;
pub(crate) use reload::{exec_with_open_cards, restore_open_cards};

type ClientTx = UnboundedSender<StdinInputRequest>;

type EventTx = UnboundedSender<ServerEvent>;

/// What the swarm knows about a session that runs without a client.
#[derive(Default)]
pub(crate) struct SpawnInfo {
    /// The spawn chain above the session: its spawner first, the root last,
    /// empty for a session nobody spawned.
    pub(crate) ancestors: Vec<String>,
    /// The label its spawner gave it, if any.
    pub(crate) label: Option<String>,
}

/// Finds the [`SpawnInfo`] of a session.
pub(crate) type AncestorLookup =
    Arc<dyn Fn(&str) -> Pin<Box<dyn Future<Output = SpawnInfo> + Send>> + Send + Sync>;

/// How a card names a worker: its spawn label, else its generated name.
pub(crate) fn worker_name(session_id: &str, label: Option<&str>) -> String {
    remote::worker_name(session_id, label)
}

#[derive(Default)]
struct State {
    /// Pending asks by ask id.
    pending: HashMap<String, Pending>,
    deferred: HashMap<String, Deferred>,
    parked: HashMap<String, ask::ParkedCard>,
    /// Attached clients by session id.
    clients: HashMap<String, Vec<Client>>,
    /// Sessions that run without a client of their own and how to find their
    /// spawners.
    spawn_chains: HashMap<String, AncestorLookup>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);
static NEXT: AtomicU64 = AtomicU64::new(1);

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

struct Client {
    id: u64,
    target: ClientTx,
    owner_ui: bool,
    desktop: DesktopCapabilities,
    /// How other clients name this one when it answers.
    who: String,
    /// Where to say that an ask shown here closed; `None` for clients that
    /// cannot show it.
    events: Option<EventTx>,
    #[cfg(test)]
    notices: Option<UnboundedSender<AskClosedNotice>>,
}

impl Client {
    fn live(&self) -> bool {
        !self.target.is_closed()
    }

    fn can_answer(&self, kind: AskKind) -> bool {
        self.owner_ui || !kind.is_owner_approval()
    }
}

struct Pending {
    generation: u64,
    request_id: String,
    /// The tool call (or approval) that asked; the card's `tool_call_id`.
    call: String,
    requester: String,
    /// Spawner first, root last.
    chain: Vec<String>,
    /// What the card calls the requester when it is shown away from it.
    worker: String,
    questions: Vec<AskQuestion>,
    revision: u64,
    body: Option<Box<View>>,
    kind: AskKind,
    /// The requester's own channel when it has no registered client.
    direct: Option<ClientTx>,
    /// The session whose clients show the card.
    presented_to: Option<String>,
    ever_presented: bool,
    /// The registered clients the card was sent to, told when it closes.
    shown_on: Vec<u64>,
    deferred: bool,
    answer: oneshot::Sender<Result<AnsweredAsk, AskFailure>>,
    context_reply: Option<oneshot::Sender<Result<AnsweredAsk, AskFailure>>>,
    mcp_scope: Option<ask::Scope>,
    closed: CancellationToken,
    owner_wait: Option<owner_wait::Wait>,
    /// The attached client that opened this ask, when the session's agent
    /// did not. Only that path may update or withdraw it, and a message typed
    /// in the chat never answers it: it is not the turn's question.
    opener: Option<AskOpener>,
    /// Set for a card whose answer lives on R (hidden locally on W).
    remote: Option<remote::RemoteCard>,
}

impl Pending {
    fn visible_to_coordinator(&self, session: &str) -> bool {
        self.remote.is_none() && self.opener.is_none() && self.chain.iter().any(|id| id == session)
    }

    fn complete(self, response: Result<AskResponse, AskFailure>, by: &str) {
        let result = response.map(|response| AnsweredAsk {
            questions: self.questions,
            response,
            by: by.to_owned(),
        });
        if let Some(context_reply) = self.context_reply {
            let _ = context_reply.send(result.clone());
        }
        let _ = self.answer.send(result);
    }

    fn validate_reply(&self, mut response: AskResponse) -> Result<AskResponse, AskAnswerRejection> {
        remote::check_response_size(self.remote.is_some(), &response)?;
        if self.remote.is_none() && self.revision != response.revision.unwrap_or(0) {
            return Err(AskAnswerRejection::RevisionChanged);
        }
        if response.is_declined() {
            return Ok(response);
        }
        let fields = body_fields(self.body.as_deref()).map_err(field_rejection)?;
        let malformed = |message: &str| AskAnswerRejection::FieldInvalid {
            field_id: "form".into(),
            message: message.into(),
        };
        if self.questions.is_empty() {
            if response.answers.is_some() || response.fields.is_none() {
                return Err(malformed("Submit the form as named fields"));
            }
        } else if response.answers.is_none() {
            return Err(malformed("Use the card's choice controls"));
        }
        if self.kind.is_question()
            && let Some(answers) = &response.answers
        {
            for (index, answer) in answers.iter().enumerate() {
                let reject = |message: &str| AskAnswerRejection::FieldInvalid {
                    field_id: format!("question_{}", index + 1),
                    message: message.into(),
                };
                let question = self
                    .questions
                    .get(index)
                    .ok_or_else(|| reject("Unknown question"))?;
                let mut seen = std::collections::HashSet::new();
                if (!question.multi_select && answer.selected.len() > 1)
                    || answer.selected.iter().any(|label| {
                        !seen.insert(label)
                            || !question.options.iter().any(|option| option.label == *label)
                    })
                {
                    return Err(reject("Choose an offered option for this question"));
                }
            }
        }
        if let Some(values) = response.fields.take() {
            response.fields =
                Some(form::validate_values(&fields, values).map_err(field_rejection)?);
        }
        Ok(response)
    }

    fn sessions(&self) -> impl Iterator<Item = &str> {
        presentation_sessions(
            &self.requester,
            &self.chain,
            self.kind.is_question() && self.opener.is_none(),
        )
    }

    fn withdrawal(&self, stopped: &str) -> AskClosure {
        let reason = if self.kind.is_human_approval() {
            format!(
                "This approval was withdrawn because the {stopped} stopped before anyone answered."
            )
        } else {
            format!("The {stopped} that asked this question stopped before anyone answered.")
        };
        AskClosure::Withdrawn { reason }
    }

    fn questions_for(&self, session: &str) -> Vec<AskQuestion> {
        if self.remote.is_some() {
            return remote::questions(self);
        }
        let mut questions = self.questions.clone();
        if session != self.requester && self.kind.is_question() {
            for question in &mut questions {
                question.question = format!("Worker \"{}\": {}", self.worker, question.question);
            }
        }
        questions
    }

    /// What a card shown on `session` names as its asker: the opening client,
    /// and the worker when it is shown away from the worker's own session.
    fn requester_label(&self, session: &str) -> Option<String> {
        if let Some(remote) = &self.remote {
            return Some(remote.label.clone());
        }
        let away = session != self.requester;
        match &self.opener {
            Some(opener) if away => Some(format!("{} for {}", opener.client, self.worker)),
            Some(opener) => Some(opener.client.clone()),
            None => away.then(|| self.worker.clone()),
        }
    }

    fn snapshot(&self, session: &str) -> ServerEvent {
        ServerEvent::AskUserRequest {
            request_id: self.request_id.clone(),
            questions: self.questions_for(session),
            tool_call_id: self.call.clone(),
            requester_label: self.requester_label(session),
            kind: self.kind,
            revision: Some(self.revision),
            body: self.body.clone(),
            opened_by: self.opener.clone(),
        }
    }
}

fn field_rejection(error: FieldError) -> AskAnswerRejection {
    AskAnswerRejection::FieldInvalid {
        field_id: error.field_id,
        message: error.message,
    }
}

fn body_fields(body: Option<&View>) -> Result<Vec<Field<'_>>, FieldError> {
    body.map(form::fields)
        .transpose()
        .map(Option::unwrap_or_default)
}

fn validate_card(
    kind: AskKind,
    questions: &[AskQuestion],
    body: Option<&View>,
) -> anyhow::Result<bool> {
    let fields = body_fields(body)?;
    if kind.is_question() {
        anyhow::ensure!(
            questions.is_empty() != fields.is_empty(),
            "use either questions or a body with form fields"
        );
    } else {
        anyhow::ensure!(
            fields
                .iter()
                .all(|field| !field.props.required && !field.id.starts_with("question_")),
            "approval context fields must be optional and cannot use a question_ field ID"
        );
    }
    Ok(!fields.is_empty())
}

/// One place a card can be shown: a registered client (by id) or the asker's
/// own channel.
type Target = (Option<u64>, ClientTx);

/// Where a nested worker's card may be shown: its own session and spawner
/// only when it is one level below the root, otherwise the root alone.
fn presentation_sessions<'a>(
    requester: &'a str,
    chain: &'a [String],
    worker_question: bool,
) -> impl Iterator<Item = &'a str> {
    let owner_only = chain.len() > 1 || (worker_question && !chain.is_empty());
    (!owner_only)
        .then_some(requester)
        .into_iter()
        .chain(chain.last().map(String::as_str))
}

/// The nearest session up the chain with a client that may answer, and those
/// clients.
fn reachable(state: &State, pending: &Pending) -> Option<(String, Vec<Target>)> {
    if pending.remote.is_some() {
        return remote::reachable(state, pending);
    }
    // A stopped session is not woken or asked on behalf of its descendants: the
    // stop marker outlives restarts, so a card never lands on it again.
    pending
        .sessions()
        .filter(|session| !crate::turn_activity::session_is_stopped(session))
        .find_map(|session| {
            let mut targets: Vec<Target> = state
                .clients
                .get(session)
                .into_iter()
                .flatten()
                .filter(|client| client.live() && client.can_answer(pending.kind))
                .map(|client| (Some(client.id), client.target.clone()))
                .collect();
            if targets.is_empty()
                && session == pending.requester
                && !pending.kind.is_owner_approval()
            {
                targets.extend(
                    pending
                        .direct
                        .clone()
                        .filter(|tx| !tx.is_closed())
                        .map(|tx| (None, tx)),
                );
            }
            (!targets.is_empty()).then(|| (session.to_owned(), targets))
        })
}

fn client_by_id(state: &State, id: u64) -> Option<&Client> {
    state
        .clients
        .values()
        .flatten()
        .find(|client| client.id == id)
}

/// Tell every client the card was shown on, except the one that answered it,
/// that it no longer takes an answer.
fn announce_closed(state: &State, pending: &Pending, closure: &AskClosure, except: Option<u64>) {
    if pending.deferred
        && let AskClosure::Withdrawn { reason } = closure
    {
        let record =
            crate::protocol::AskRecord::withdrawn(pending.questions.clone(), reason.clone());
        settle_open_ask(state, pending, &record);
    }
    for id in pending.shown_on.iter().filter(|id| Some(**id) != except) {
        let Some(client) = client_by_id(state, *id) else {
            continue;
        };
        if let Some(events) = &client.events {
            let _ = events.send(ServerEvent::AskClosed {
                request_id: pending.request_id.clone(),
                closure: closure.clone(),
            });
        }
        #[cfg(test)]
        if let Some(notices) = &client.notices {
            let _ = notices.send(AskClosedNotice {
                request_id: pending.request_id.clone(),
                closure: closure.clone(),
            });
        }
    }
}

/// Send the card to one client and record it there.
fn show(state: &mut State, request_id: &str, session: &str, target: &Target) -> bool {
    let Some(pending) = state.pending.get(request_id) else {
        return false;
    };
    let shown = match target
        .0
        .and_then(|id| client_by_id(state, id))
        .and_then(|client| client.events.as_ref())
    {
        Some(events) => events.send(pending.snapshot(session)).is_ok(),
        None => dispatch(pending, session, target),
    };
    if shown && let Some(pending) = state.pending.get_mut(request_id) {
        pending.ever_presented = true;
        if let Some(id) = target.0
            && !pending.shown_on.contains(&id)
        {
            pending.shown_on.push(id);
        }
    }
    shown
}

/// Who answered an ask.
#[derive(Clone, Copy)]
enum Answerer {
    /// The client with this id, or the asker's own channel.
    Client(Option<u64>),
    /// A message typed in the session.
    Text,
}

/// Send the card to one client and route its reply back to the entry.
fn dispatch(pending: &Pending, session: &str, (client, target): &Target) -> bool {
    let questions = match serde_json::to_value(pending.questions_for(session)) {
        Ok(questions) => questions,
        Err(error) => {
            crate::logging::error(&format!(
                "Cannot encode ask {}: {error}",
                pending.request_id
            ));
            return false;
        }
    };
    let (response_tx, response_rx) = oneshot::channel();
    let request = StdinInputRequest {
        request_id: pending.request_id.clone(),
        prompt: pending.call.clone(),
        is_password: false,
        ask_questions: Some(questions),
        ask_requester_label: pending.requester_label(session),
        response_tx,
    };
    if target.send(request).is_err() {
        return false;
    }
    let request_id = pending.request_id.clone();
    let generation = pending.generation;
    let closed = pending.closed.clone();
    let answerer = Answerer::Client(*client);
    tokio::spawn(async move {
        tokio::select! {
            reply = response_rx => {
                if let Ok(raw) = reply {
                    resolve(&request_id, generation, raw, answerer);
                }
            }
            _ = closed.cancelled() => {}
        }
    });
    true
}

/// Show an unpresented ask on the nearest reachable client.
fn present(state: &mut State, request_id: &str) {
    let Some(pending) = state.pending.get(request_id) else {
        return;
    };
    let Some((session, targets)) = reachable(state, pending) else {
        return;
    };
    let shown = targets
        .iter()
        .filter(|target| show(state, request_id, &session, target))
        .count();
    if shown > 0
        && let Some(pending) = state.pending.get_mut(request_id)
    {
        pending.presented_to = Some(session);
    }
}

fn by_generation(state: &State, filter: impl Fn(&Pending) -> bool) -> Vec<String> {
    let mut asks: Vec<_> = state
        .pending
        .values()
        .filter(|pending| filter(pending))
        .map(|pending| (pending.generation, pending.request_id.clone()))
        .collect();
    asks.sort_unstable();
    asks.into_iter().map(|(_, id)| id).collect()
}

/// Deliver a client's reply to the waiter and drop the entry. A stale
/// generation (the ask was asked again) is ignored. Every other client the
/// card was shown on is told who answered it.
fn resolve(request_id: &str, generation: u64, raw: String, answerer: Answerer) {
    let mut state = state();
    let Some(pending) = state
        .pending
        .get(request_id)
        .filter(|pending| pending.generation == generation)
    else {
        return;
    };
    let response = match serde_json::from_str::<AskResponse>(&raw) {
        Ok(response) => {
            let Ok(response) = pending.validate_reply(response) else {
                return;
            };
            Ok(response)
        }
        Err(error)
            if !pending.deferred && pending.revision == 0 && !pending.questions.is_empty() =>
        {
            Err(AskFailure::Invalid(error.to_string()))
        }
        Err(_) => return,
    };
    if let Err(reason) = finish_answer(&mut state, request_id, response, answerer) {
        crate::logging::warn(&format!("Decision reply was not accepted: {reason:?}"));
    }
}

fn finish_answer(
    state: &mut State,
    request_id: &str,
    response: Result<AskResponse, AskFailure>,
    answerer: Answerer,
) -> Result<(), AskAnswerRejection> {
    let pending = state
        .pending
        .get(request_id)
        .ok_or(AskAnswerRejection::NotPending)?;
    let delivery_id = if pending.deferred
        && state.deferred.contains_key(request_id)
        && !state.parked.contains_key(request_id)
        && let Ok(response) = &response
    {
        let record = crate::protocol::AskRecord::new(pending.questions.clone(), response.clone());
        Some(
            crate::wake_store::persist_decision(&pending.requester, request_id, &record).map_err(
                |error| {
                    crate::logging::warn(&format!("Could not save decision answer: {error:#}"));
                    AskAnswerRejection::FieldInvalid {
                        field_id: "answer".into(),
                        message: "Could not save this answer. Please try again.".into(),
                    }
                },
            )?,
        )
    } else {
        None
    };
    let Some(pending) = state.pending.remove(request_id) else {
        return Err(AskAnswerRejection::NotPending);
    };
    let (by, except) = match answerer {
        Answerer::Client(id) => (
            id.and_then(|id| client_by_id(state, id))
                .map_or_else(|| "another client".to_owned(), |client| client.who.clone()),
            id,
        ),
        Answerer::Text => ("a message typed in the chat".to_owned(), None),
    };
    let closure = AskClosure::Answered { by: by.clone() };
    let (response, saved_grant) = ask::apply_saved_grant(state, &pending, response, &closure, &by);
    close_answer(
        state,
        pending,
        response,
        &closure,
        except,
        (&by, saved_grant),
        delivery_id,
    );
    Ok(())
}

fn close_answer(
    state: &mut State,
    pending: Pending,
    response: Result<AskResponse, AskFailure>,
    closure: &AskClosure,
    except: Option<u64>,
    (by, saved_grant): (&str, Option<SavedGrant>),
    delivery_id: Option<String>,
) {
    if let Some(parked) = state.parked.get_mut(&pending.request_id) {
        parked.record(&pending, response.clone(), by, saved_grant);
    }
    if pending.deferred
        && let Ok(response) = &response
    {
        let record = crate::protocol::AskRecord::new(pending.questions.clone(), response.clone());
        settle_open_ask(state, &pending, &record);
    }
    if let Some(delivery_id) = delivery_id {
        crate::bus::Bus::global().publish(crate::bus::BusEvent::AskAnswered(
            crate::bus::AskAnswered {
                session_id: pending.requester.clone(),
                delivery_id,
            },
        ));
    }
    announce_closed(state, &pending, closure, except);
    pending.closed.cancel();
    pending.complete(response, by);
}

fn settle_open_ask(state: &State, pending: &Pending, record: &crate::protocol::AskRecord) {
    if let Err(error) = crate::session::store_open_ask(&pending.requester, &pending.call, record) {
        crate::logging::warn(&format!("Could not store open decision: {error:#}"));
    }
    let event = ServerEvent::AskSettled {
        tool_call_id: pending.call.clone(),
        record: Box::new(record.clone()),
    };
    for client in state.clients.get(&pending.requester).into_iter().flatten() {
        if let Some(events) = &client.events {
            let _ = events.send(event.clone());
        }
    }
}

/// Removes the entry when the waiting call is dropped (cancelled turn, reload).
struct Entry {
    request_id: String,
    generation: u64,
    withdraw_on_drop: bool,
    /// The answer lives on R; the request ID carries the remote prefix.
    remote: bool,
}

impl Drop for Entry {
    fn drop(&mut self) {
        if !self.withdraw_on_drop {
            return;
        }
        if self.remote {
            remote::withdraw_deferred_on_drop(&self.request_id);
        }
        let mut state = state();
        if ask::detach(&mut state, &self.request_id, self.generation) {
            return;
        }
        if state
            .pending
            .get(&self.request_id)
            .is_some_and(|pending| pending.generation == self.generation)
            && let Some(pending) = state.pending.remove(&self.request_id)
        {
            announce_closed(&state, &pending, &pending.withdrawal("turn"), None);
            pending.closed.cancel();
            if pending.context_reply.is_some() {
                state.deferred.remove(&self.request_id);
            }
        }
    }
}

/// One thing a person must answer.
pub(crate) struct AskRequest {
    /// The session whose tool call asks.
    pub(crate) requester: String,
    /// Identifies the ask (`ask-<call>`) and is the card's `tool_call_id`.
    pub(crate) call: String,
    pub(crate) questions: Vec<AskQuestion>,
    pub(crate) kind: AskKind,
    /// The sessions above the requester; `None` looks them up.
    pub(crate) chain: Option<Vec<String>>,
    /// The requester's own channel when it has no registered client.
    pub(crate) direct: Option<ClientTx>,
    /// How long to wait for a client to appear; `None` waits as long as it takes.
    pub(crate) attach_wait: Option<Duration>,
    /// Whether the requester is a turn parked on this ask (see
    /// [`crate::turn_activity`]).
    pub(crate) parks_turn: bool,
}

/// Why an ask ended without an answer from a person.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum AskFailure {
    /// No client was reachable within the caller's bound.
    NoClient,
    /// The entry was withdrawn: the asker stopped or the ask was asked again.
    Withdrawn,
    WithdrawnWithReason(String),
    /// A client replied with something that is not an `AskResponse`.
    Invalid(String),
    ApprovalNotSaved(String),
}

impl std::fmt::Display for AskFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoClient => f.write_str("no interactive client is attached"),
            Self::Withdrawn => f.write_str("ask was withdrawn before it was answered"),
            Self::WithdrawnWithReason(reason) => write!(f, "ask was withdrawn: {reason}"),
            Self::Invalid(error) => write!(f, "invalid interactive ask response: {error}"),
            Self::ApprovalNotSaved(error) => f.write_str(error),
        }
    }
}

impl std::error::Error for AskFailure {}

/// Ask a person and wait for their answer.
pub(crate) async fn ask(request: AskRequest) -> Result<AskResponse, AskFailure> {
    let kind = request.kind;
    let body = kind.is_human_approval().then(approval_note_body);
    let response = ask_with_body(request, body).await?.response;
    if let Some(note) = response.approval_note() {
        match kind {
            AskKind::ComputerUse => {
                if let Err(error) =
                    COMPUTER_REASONING.try_with(|slot| slot.set(Some(note.to_owned())))
                {
                    crate::logging::debug(&format!(
                        "approval note left no computer reasoning slot: {error}"
                    ));
                }
            }
            AskKind::PremiumSpawn => {
                if let Err(error) =
                    SPAWN_REASONING.try_with(|slot| slot.borrow_mut().push(note.to_owned()))
                {
                    crate::logging::debug(&format!(
                        "approval note left no spawn reasoning slot: {error}"
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(response)
}

/// Present an ask now, then hand the waiter to its caller. Dropping the waiter
/// withdraws the card, including if it was never polled.
#[cfg(target_os = "macos")]
pub(super) async fn present_ask(
    request: AskRequest,
) -> Result<Pin<Box<dyn Future<Output = Result<AskResponse, AskFailure>> + Send>>, AskFailure> {
    if let Some(waiter) = remote::present_approval(&request).await? {
        return Ok(waiter);
    }
    let (entry, answer_rx) = ask::register(request, None, false, None, None, None).await?;
    if state()
        .pending
        .get(&entry.request_id)
        .is_some_and(|pending| pending.presented_to.is_none())
    {
        return Err(AskFailure::NoClient);
    }
    let answer_rx = answer_rx.expect("blocking ask has a receiver");
    Ok(Box::pin(async move {
        let _entry = entry;
        Ok(answer_rx
            .await
            .map_err(|_| AskFailure::Withdrawn)??
            .response)
    }))
}

tokio::task_local! {
    static COMPUTER_REASONING: std::cell::Cell<Option<String>>;
    pub(crate) static SPAWN_REASONING: std::cell::RefCell<Vec<String>>;
}

pub(super) async fn capture_computer_reasoning<F: Future>(
    effect: F,
) -> (F::Output, Option<String>) {
    COMPUTER_REASONING
        .scope(std::cell::Cell::new(None), async {
            let result = effect.await;
            (result, COMPUTER_REASONING.with(std::cell::Cell::take))
        })
        .await
}

/// Run `future` inside a spawn-reasoning scope and return its result with the
/// approval notes the scoped call collected.
pub(crate) async fn with_spawn_reasoning<F: Future>(future: F) -> (F::Output, Vec<String>) {
    SPAWN_REASONING
        .scope(std::cell::RefCell::new(Vec::new()), async {
            let result = future.await;
            (result, SPAWN_REASONING.with(std::cell::RefCell::take))
        })
        .await
}

pub(super) fn approval_note_body() -> Box<View> {
    static BODY: LazyLock<View> = LazyLock::new(|| {
        jcode_applet_types::compile_express(
            r#"root = Form([{"type":"input","bind":"approval_note","multiline":true,"field":{"label":"Note to the agent (optional)","max_length":4096}}])"#,
        )
        .expect("built-in approval note field")
    });
    Box::new(BODY.clone())
}

/// Result metadata key carrying the note for a call made from a codemode script.
pub(crate) const APPROVAL_NOTE_KEY: &str = "approval_note";

pub(crate) fn append_approval_note(output: &mut String, note: Option<&str>) {
    if let Some(note) = note {
        output.push_str("\n\n[User reasoning for this approval]\n");
        output.push_str(note);
    }
}

/// Withdraw everything `session_id` asked and forget its spawn chain. Called when
/// the session stops, so no card outlives the call that asked it.
pub(crate) fn withdraw(session_id: &str) {
    let (withdrawn, remote): (Vec<Pending>, Vec<String>) = {
        let mut state = state();
        ask::withdraw_session(&mut state, session_id);
        state.spawn_chains.remove(session_id);
        let mut remote = remote::take_remote_deferred(&mut state, session_id);
        state.deferred.retain(|_, ask| ask.requester != session_id);
        let ids = by_generation(&state, |pending| pending.requester == session_id);
        let withdrawn: Vec<Pending> = ids
            .iter()
            .filter_map(|id| state.pending.remove(id))
            .collect();
        for pending in &withdrawn {
            if pending.remote.is_some() {
                remote.push(pending.request_id.clone());
            }
            announce_closed(&state, pending, &pending.withdrawal("session"), None);
        }
        // Cards a descendant still has open move to the next reachable
        // session; a stopped session must not wake and is skipped.
        for id in by_generation(&state, |pending| {
            pending.presented_to.as_deref() == Some(session_id)
        }) {
            if let Some(pending) = state.pending.get_mut(&id) {
                pending.presented_to = None;
            }
            present(&mut state, &id);
        }
        (withdrawn, remote)
    };
    for pending in withdrawn {
        pending.closed.cancel();
    }
    remote::withdraw_remote_cards(remote);
}

/// Record how to find the spawners of a session that runs without a client.
pub(crate) fn set_spawn_chain(session_id: &str, lookup: AncestorLookup) {
    state().spawn_chains.insert(session_id.to_owned(), lookup);
}

/// The sessions above `session_id`, spawner first and root last.
pub(crate) async fn spawn_chain(session_id: &str) -> Vec<String> {
    spawn_info(session_id).await.ancestors
}

/// The spawn chain and spawn label of `session_id`.
pub(crate) async fn spawn_info(session_id: &str) -> SpawnInfo {
    let lookup = state().spawn_chains.get(session_id).cloned();
    match lookup {
        Some(lookup) => lookup(session_id).await,
        None => SpawnInfo::default(),
    }
}

/// Whether a question asked by `session_id` has a client to show on right now.
pub(crate) async fn has_reachable_client(session_id: &str) -> bool {
    let chain = spawn_chain(session_id).await;
    let state = state();
    presentation_sessions(session_id, &chain, true).any(|session| {
        state
            .clients
            .get(session)
            .is_some_and(|clients| clients.iter().any(Client::live))
    })
}

/// What a pending ask is, for authority checks on a reply.
pub(crate) fn kind_of(request_id: &str) -> Option<AskKind> {
    remote::kind_of(&state(), request_id)
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DesktopCapabilities {
    pub applets: bool,
    pub user_response: bool,
}

pub(crate) struct Attachment {
    session_id: String,
    id: u64,
    owner_ui: bool,
    desktop: DesktopCapabilities,
}

impl Attachment {
    pub(crate) fn session_is(&self, session_id: &str) -> bool {
        self.session_id == session_id
    }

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
        let (generation, mut response) = {
            let state = state();
            let pending = state
                .pending
                .get(request_id)
                .filter(eligible)
                .ok_or(AskAnswerRejection::NotPending)?;
            if response.is_declined() {
                return Err(invalid());
            }
            (pending.generation, pending.validate_reply(response)?)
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
        if pending.revision != response.revision.unwrap_or_default() {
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

    /// Name this client for the others and have it told when an ask it shows
    /// closes elsewhere.
    #[cfg(test)]
    pub(crate) fn announce_closures(&self, who: String, notices: UnboundedSender<AskClosedNotice>) {
        let mut state = state();
        if let Some(client) = state
            .clients
            .get_mut(&self.session_id)
            .and_then(|clients| clients.iter_mut().find(|client| client.id == self.id))
        {
            client.who = who;
            client.notices = Some(notices);
        }
    }

    pub(crate) fn set_desktop_capabilities(&mut self, desktop: DesktopCapabilities) {
        if self.desktop == desktop {
            return;
        }
        let mut state = state();
        if let Some(client) = state
            .clients
            .get_mut(&self.session_id)
            .and_then(|clients| clients.iter_mut().find(|client| client.id == self.id))
        {
            client.desktop = desktop;
            self.desktop = desktop;
        }
    }

    /// The asks this client was shown, oldest id first.
    pub(crate) fn pending_ask_ids(&self) -> Vec<String> {
        let state = state();
        let Some(client) = state
            .clients
            .get(&self.session_id)
            .and_then(|clients| clients.iter().find(|client| client.id == self.id))
            .filter(|client| client.live())
        else {
            return Vec::new();
        };
        let mut ids = by_generation(&state, |pending| {
            (pending.presented_to.as_deref() == Some(self.session_id.as_str())
                || pending.remote.as_ref().is_some_and(|remote| {
                    remote
                        .sessions
                        .iter()
                        .any(|s| s == self.session_id.as_str())
                }))
                && client.can_answer(pending.kind)
                && (pending.remote.is_none() || client.owner_ui)
        });
        ids.sort_unstable();
        ids
    }
}

#[cfg(test)]
pub(crate) fn attach(session_id: &str, sender: ClientTx) -> Attachment {
    attach_client(session_id, sender, false)
}

#[cfg(test)]
pub(crate) fn attach_desktop(
    session_id: &str,
) -> (
    Attachment,
    tokio::sync::mpsc::UnboundedReceiver<StdinInputRequest>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut attachment = attach(session_id, tx);
    attachment.set_desktop_capabilities(DesktopCapabilities {
        applets: true,
        user_response: true,
    });
    (attachment, rx)
}

/// Register a client for `session_id`. Every pending ask it can see is shown on
/// it: the ones already shown on this session again, in the order they were
/// asked, and the ones nobody could see yet if this is now the nearest client.
#[cfg(test)]
pub(crate) fn attach_client(session_id: &str, sender: ClientTx, owner_ui: bool) -> Attachment {
    attach_connection(
        session_id,
        sender,
        owner_ui,
        "another client".to_owned(),
        None,
    )
}

pub(crate) fn attach_connection(
    session_id: &str,
    sender: ClientTx,
    owner_ui: bool,
    who: String,
    events: Option<EventTx>,
) -> Attachment {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut state = state();
    state
        .clients
        .entry(session_id.to_owned())
        .or_default()
        .push(Client {
            id,
            target: sender.clone(),
            owner_ui,
            desktop: DesktopCapabilities::default(),
            who,
            events,
            #[cfg(test)]
            notices: None,
        });
    for request_id in by_generation(&state, |_| true) {
        let Some(pending) = state.pending.get(&request_id) else {
            continue;
        };
        if pending
            .remote
            .as_ref()
            .is_some_and(|remote| remote.sessions.iter().any(|s| s == session_id))
        {
            if owner_ui && !crate::turn_activity::session_is_stopped(session_id) {
                show(
                    &mut state,
                    &request_id,
                    session_id,
                    &(Some(id), sender.clone()),
                );
            }
            continue;
        }
        match pending.presented_to.as_deref() {
            Some(session) if session == session_id => {
                if (owner_ui || !pending.kind.is_owner_approval())
                    && !crate::turn_activity::session_is_stopped(session_id)
                {
                    show(
                        &mut state,
                        &request_id,
                        session_id,
                        &(Some(id), sender.clone()),
                    );
                }
            }
            Some(_) => {}
            None => present(&mut state, &request_id),
        }
    }
    Attachment {
        session_id: session_id.to_owned(),
        id,
        owner_ui,
        desktop: DesktopCapabilities::default(),
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        let mut state = state();
        if let Some(clients) = state.clients.get_mut(&self.session_id) {
            clients.retain(|client| client.id != self.id);
            if clients.is_empty() {
                state.clients.remove(&self.session_id);
            }
        }
        if state.clients.contains_key(&self.session_id) {
            return;
        }
        // Cards shown only on this session's gone clients move to the next
        // reachable one rather than waiting on this session to come back.
        let session = self.session_id.as_str();
        for request_id in by_generation(&state, |pending| {
            pending.presented_to.as_deref() == Some(session)
        }) {
            if let Some(pending) = state.pending.get_mut(&request_id) {
                pending.presented_to = None;
            }
            present(&mut state, &request_id);
        }
    }
}

/// Whether `session_id` has a question waiting for a person. A tool blocked on
/// an answer is not work to background, and `ask` swallows Alt+B while open.
pub(crate) fn has_pending(session_id: &str) -> bool {
    remote::has_pending(&state(), session_id)
}

/// The newest live client of `session_id`, for requests that are not asks.
pub(crate) fn sender(session_id: &str) -> Option<ClientTx> {
    remote::sender(&state(), session_id)
}

/// A typed message answers the oldest question shown on `session_id` that a
/// message may answer.
pub(crate) fn answer_with_text(
    session_id: &str,
    content: &str,
    images: Vec<(String, String)>,
) -> bool {
    if content.trim().is_empty() && images.is_empty() {
        return false;
    }
    let response = AskResponse {
        answers: Some(vec![crate::protocol::AskAnswer {
            other: Some(content.to_owned()),
            other_images: images,
            ..Default::default()
        }]),
        revision: None,
        fields: None,
    };
    let mut state = state();
    let Some(request_id) = by_generation(&state, |pending| {
        pending.presented_to.as_deref() == Some(session_id)
            && pending.kind.accepts_typed_text()
            && !pending.questions.is_empty()
            && pending.revision == 0
            && pending.opener.is_none()
            && pending.remote.is_none()
            && !state.deferred.contains_key(&pending.request_id)
    })
    .into_iter()
    .next() else {
        return false;
    };
    finish_answer(&mut state, &request_id, Ok(response), Answerer::Text).is_ok()
}

/// Send `event` to every live client attached to `session_id` that takes
/// events. Returns how many were sent to.
pub(crate) fn tell_session(session_id: &str, event: &ServerEvent) -> usize {
    let state = state();
    state
        .clients
        .get(session_id)
        .into_iter()
        .flatten()
        .filter(|client| client.live())
        .filter_map(|client| client.events.as_ref())
        .filter(|events| events.send(event.clone()).is_ok())
        .count()
}

#[cfg(test)]
#[path = "interactive_tests.rs"]
mod tests;
