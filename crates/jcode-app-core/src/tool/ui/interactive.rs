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
//! the spawn chain above them; the card is shown on the nearest client in
//! `[asker, spawner, .., root]` and, when nobody is attached, stays pending until
//! a client attaches to any of those sessions. There is no timeout and no
//! assumed answer: nothing but a person's reply resolves an ask. A caller that
//! cannot wait (an approval gate) bounds only the wait for a client to appear.
//!
//! The entry's waiter is the tool call itself; a reload drops it and the
//! persisted interrupted call is replayed through [`ask`] again.

use super::StdinInputRequest;
use crate::protocol::{
    ApprovalChoice, AskAnswer, AskAnswerRejection, AskClosure, AskKind, AskQuestion, AskResponse,
    ServerEvent,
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

type ClientTx = UnboundedSender<StdinInputRequest>;

/// Tells a client that an ask it was shown no longer takes its answer.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct AskClosedNotice {
    pub(crate) request_id: String,
    pub(crate) closure: AskClosure,
}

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
    label
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .or_else(|| crate::id::extract_session_name(session_id))
        .unwrap_or(session_id)
        .to_owned()
}

#[derive(Default)]
struct State {
    /// Pending asks by ask id.
    pending: HashMap<String, Pending>,
    deferred: HashMap<String, Deferred>,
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
    /// The registered clients the card was sent to, told when it closes.
    shown_on: Vec<u64>,
    answer: oneshot::Sender<Result<AnsweredAsk, AskFailure>>,
    context_reply: Option<oneshot::Sender<Result<AnsweredAsk, AskFailure>>>,
    mcp_scope: Option<super::mcp_approval::Scope>,
    closed: CancellationToken,
}

impl Pending {
    fn complete(self, response: Result<AskResponse, AskFailure>) {
        let result = response.map(|response| AnsweredAsk {
            questions: self.questions,
            response,
        });
        if let Some(context_reply) = self.context_reply {
            let _ = context_reply.send(result.clone());
        }
        let _ = self.answer.send(result);
    }

    fn validate_reply(&self, mut response: AskResponse) -> Result<AskResponse, AskAnswerRejection> {
        if self.revision != response.revision.unwrap_or(0) {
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
        presentation_sessions(&self.requester, &self.chain)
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
        let mut questions = self.questions.clone();
        if session != self.requester && self.kind.is_question() {
            for question in &mut questions {
                question.question = format!("Worker \"{}\": {}", self.worker, question.question);
            }
        }
        questions
    }

    fn snapshot(&self, session: &str) -> ServerEvent {
        ServerEvent::AskUserRequest {
            request_id: self.request_id.clone(),
            questions: self.questions_for(session),
            tool_call_id: self.call.clone(),
            requester_label: (session != self.requester).then(|| self.worker.clone()),
            kind: self.kind,
            revision: Some(self.revision),
            body: self.body.clone(),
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
) -> impl Iterator<Item = &'a str> {
    let nested = chain.len() > 1;
    (!nested).then_some(requester).into_iter().chain(
        chain
            .iter()
            .skip(if nested { chain.len() - 1 } else { 0 })
            .map(String::as_str),
    )
}

/// The nearest session up the chain with a client that may answer, and those
/// clients.
fn reachable(state: &State, pending: &Pending) -> Option<(String, Vec<Target>)> {
    pending.sessions().find_map(|session| {
        let mut targets: Vec<Target> = state
            .clients
            .get(session)
            .into_iter()
            .flatten()
            .filter(|client| client.live() && client.can_answer(pending.kind))
            .map(|client| (Some(client.id), client.target.clone()))
            .collect();
        if targets.is_empty() && session == pending.requester && !pending.kind.is_owner_approval() {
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
    if shown
        && let Some(id) = target.0
        && let Some(pending) = state.pending.get_mut(request_id)
        && !pending.shown_on.contains(&id)
    {
        pending.shown_on.push(id);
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
        ask_requester_label: (session != pending.requester).then(|| pending.worker.clone()),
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
        Err(error) if pending.revision == 0 && !pending.questions.is_empty() => {
            Err(AskFailure::Invalid(error.to_string()))
        }
        Err(_) => return,
    };
    finish_answer(&mut state, request_id, response, answerer);
}

fn finish_answer(
    state: &mut State,
    request_id: &str,
    response: Result<AskResponse, AskFailure>,
    answerer: Answerer,
) {
    let Some(pending) = state.pending.remove(request_id) else {
        return;
    };
    let (by, except) = match answerer {
        Answerer::Client(id) => (
            id.and_then(|id| client_by_id(state, id))
                .map_or_else(|| "another client".to_owned(), |client| client.who.clone()),
            id,
        ),
        Answerer::Text => ("a message typed in the chat".to_owned(), None),
    };
    let closure = AskClosure::Answered { by };
    let mut response = response;
    if let Some(scope) = &pending.mcp_scope
        && let Ok(answer) = &response
    {
        let choice = super::mcp_approval::decision(answer);
        if matches!(
            choice,
            ApprovalChoice::AllowForSession
                | ApprovalChoice::AlwaysAllowTool
                | ApprovalChoice::AlwaysAllowServer
        ) {
            match scope.save(&pending.requester, choice) {
                Ok(()) => {
                    let ids = by_generation(state, |other| {
                        other.mcp_scope.as_ref().is_some_and(|candidate| {
                            candidate.project_dir == scope.project_dir
                                && candidate.server == scope.server
                                && (choice == ApprovalChoice::AlwaysAllowServer
                                    || candidate.tool == scope.tool)
                                && (choice != ApprovalChoice::AllowForSession
                                    || other.requester == pending.requester)
                        })
                    });
                    for id in ids {
                        let other = state
                            .pending
                            .remove(&id)
                            .expect("matching pending approval");
                        let resolved = covered_reply(other.revision, answer.approval_note());
                        close_answer(state, other, Ok(resolved), &closure, None);
                    }
                }
                Err(error) => {
                    let mut message = format!(
                        "MCP tool '{}' on server '{}' was not run: the grant could not be saved ({error:#}). Answer \"Allow once\" to run it once.",
                        scope.tool, scope.server
                    );
                    append_approval_note(&mut message, answer.approval_note());
                    response = Err(AskFailure::ApprovalNotSaved(message));
                }
            }
        }
    }
    close_answer(state, pending, response, &closure, except);
}

fn close_answer(
    state: &State,
    pending: Pending,
    response: Result<AskResponse, AskFailure>,
    closure: &AskClosure,
    except: Option<u64>,
) {
    announce_closed(state, &pending, closure, except);
    pending.closed.cancel();
    pending.complete(response);
}

fn covered_reply(revision: u64, note: Option<&str>) -> AskResponse {
    AskResponse {
        revision: Some(revision),
        answers: Some(vec![AskAnswer {
            selected: vec![ApprovalChoice::AllowOnce.label().into()],
            ..AskAnswer::default()
        }]),
        fields: note.map(|note| {
            [(
                "approval_note".into(),
                serde_json::Value::String(note.into()),
            )]
            .into()
        }),
    }
}

/// Removes the entry when the waiting call is dropped (cancelled turn, reload).
struct Entry {
    request_id: String,
    generation: u64,
    withdraw_on_drop: bool,
}

impl Drop for Entry {
    fn drop(&mut self) {
        if !self.withdraw_on_drop {
            return;
        }
        let mut state = state();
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
#[derive(Clone, Debug)]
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
                let _ = COMPUTER_REASONING.try_with(|slot| slot.set(Some(note.to_owned())));
            }
            AskKind::PremiumSpawn => {
                let _ = SPAWN_REASONING.try_with(|slot| slot.borrow_mut().push(note.to_owned()));
            }
            _ => {}
        }
    }
    Ok(response)
}

/// Present an ask now, then hand the waiter to its caller. Dropping the waiter
/// withdraws the card, including if it was never polled.
pub(super) async fn present_ask(
    request: AskRequest,
) -> Result<impl Future<Output = Result<AskResponse, AskFailure>>, AskFailure> {
    let (entry, answer_rx) = register(request, None, false, None).await?;
    if state()
        .pending
        .get(&entry.request_id)
        .is_some_and(|pending| pending.presented_to.is_none())
    {
        return Err(AskFailure::NoClient);
    }
    let answer_rx = answer_rx.expect("blocking ask has a receiver");
    Ok(async move {
        let _entry = entry;
        Ok(answer_rx
            .await
            .map_err(|_| AskFailure::Withdrawn)??
            .response)
    })
}

tokio::task_local! {
    pub(super) static COMPUTER_REASONING: std::cell::Cell<Option<String>>;
    pub(crate) static SPAWN_REASONING: std::cell::RefCell<Vec<String>>;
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

#[derive(Clone)]
pub(super) struct AnsweredAsk {
    pub questions: Vec<AskQuestion>,
    pub response: AskResponse,
}

type AnswerRx = oneshot::Receiver<Result<AnsweredAsk, AskFailure>>;

struct Deferred {
    requester: String,
    generation: u64,
    answer: AnswerRx,
    observes_approval: bool,
}

fn deferred_capacity(state: &State, requester: &str) -> bool {
    state
        .deferred
        .values()
        .filter(|ask| ask.requester == requester)
        .count()
        < 8
}

pub(super) async fn ask_with_body(
    request: AskRequest,
    body: Option<Box<View>>,
) -> Result<AnsweredAsk, AskFailure> {
    prepare_ask(request, body, None).await?.await
}

pub(super) async fn prepare_ask(
    request: AskRequest,
    body: Option<Box<View>>,
    mcp_scope: Option<super::mcp_approval::Scope>,
) -> Result<impl Future<Output = Result<AnsweredAsk, AskFailure>> + use<>, AskFailure> {
    let (requester, call, attach_wait, parks_turn) = (
        request.requester.clone(),
        request.call.clone(),
        request.attach_wait,
        request.parks_turn,
    );
    let (entry, answer_rx) = register(request, body, false, mcp_scope).await?;
    Ok(async move {
        wait_for_answer(
            entry,
            answer_rx.expect("blocking ask has a receiver"),
            &requester,
            &call,
            attach_wait,
            parks_turn,
        )
        .await
    })
}

pub(super) async fn open(
    request: AskRequest,
    body: Option<Box<View>>,
) -> Result<String, AskFailure> {
    Ok(register(request, body, true, None)
        .await?
        .0
        .request_id
        .clone())
}

async fn register(
    request: AskRequest,
    body: Option<Box<View>>,
    deferred: bool,
    mcp_scope: Option<super::mcp_approval::Scope>,
) -> Result<(Entry, Option<AnswerRx>), AskFailure> {
    let AskRequest {
        requester,
        call,
        questions,
        kind,
        chain,
        direct,
        ..
    } = request;
    validate_card(kind, &questions, body.as_deref())
        .map_err(|error| AskFailure::Invalid(error.to_string()))?;
    let info = spawn_info(&requester).await;
    let worker = worker_name(&requester, info.label.as_deref());
    let chain = chain.unwrap_or(info.ancestors);
    let generation = NEXT.fetch_add(1, Ordering::Relaxed);
    let request_id = if deferred {
        format!("ask-{call}-{generation}")
    } else {
        format!("ask-{call}")
    };
    let (answer_tx, answer_rx) = oneshot::channel();
    let mut answer_rx = Some(answer_rx);
    {
        let mut state = state();
        if deferred {
            if !deferred_capacity(&state, &requester) {
                return Err(AskFailure::Invalid(
                    "wait on or withdraw an open ask before opening another (limit: 8)".into(),
                ));
            }
            state.deferred.insert(
                request_id.clone(),
                Deferred {
                    requester: requester.clone(),
                    generation,
                    answer: answer_rx.take().expect("ask receiver"),
                    observes_approval: false,
                },
            );
        }
        let previous = state.pending.insert(
            request_id.clone(),
            Pending {
                generation,
                request_id: request_id.clone(),
                call: call.clone(),
                requester: requester.clone(),
                chain,
                worker,
                questions,
                revision: 0,
                body,
                kind,
                direct,
                presented_to: None,
                shown_on: Vec::new(),
                answer: answer_tx,
                context_reply: None,
                mcp_scope,
                closed: CancellationToken::new(),
            },
        );
        if let Some(previous) = previous {
            previous.closed.cancel();
        }
        if state.pending[&request_id]
            .mcp_scope
            .as_ref()
            .is_some_and(|scope| scope.already_granted(&state.pending[&request_id].requester))
        {
            if let Some(pending) = state.pending.remove(&request_id) {
                pending.complete(Ok(covered_reply(0, None)));
            }
        } else {
            present(&mut state, &request_id);
        }
    }
    let entry = Entry {
        request_id: request_id.clone(),
        generation,
        withdraw_on_drop: !deferred,
    };
    Ok((entry, answer_rx))
}

async fn wait_for_answer(
    entry: Entry,
    answer_rx: AnswerRx,
    requester: &str,
    call: &str,
    attach_wait: Option<Duration>,
    parks_turn: bool,
) -> Result<AnsweredAsk, AskFailure> {
    let wait = async {
        let mut answer_rx = std::pin::pin!(answer_rx);
        if let Some(bound) = attach_wait {
            tokio::select! {
                answer = &mut answer_rx => return answer.map_err(|_| AskFailure::Withdrawn)?,
                _ = tokio::time::sleep(bound) => {}
            }
            // An entry that is gone was answered or withdrawn: its waiter says which.
            let unshown = state()
                .pending
                .get(&entry.request_id)
                .is_some_and(|pending| {
                    pending.generation == entry.generation && pending.presented_to.is_none()
                });
            if unshown {
                return Err(AskFailure::NoClient);
            }
        }
        answer_rx.await.map_err(|_| AskFailure::Withdrawn)?
    };
    if parks_turn {
        crate::turn_activity::global()
            .wait_for_ask(requester, call, wait)
            .await
    } else {
        wait.await
    }
}

pub(super) async fn wait(
    requester: &str,
    call: &str,
    request_id: String,
) -> Result<AnsweredAsk, AskFailure> {
    let deferred = {
        let mut state = state();
        if state
            .deferred
            .get(&request_id)
            .is_none_or(|ask| ask.requester != requester)
        {
            return Err(AskFailure::Invalid(
                "no open ask with that ID in this session".into(),
            ));
        }
        state.deferred.remove(&request_id).expect("owned ask")
    };
    let entry = Entry {
        request_id,
        generation: deferred.generation,
        withdraw_on_drop: !deferred.observes_approval,
    };
    wait_for_answer(
        entry,
        deferred.answer,
        requester,
        call,
        None,
        !deferred.observes_approval,
    )
    .await
}

pub(super) fn owned_pending(requester: &str) -> Vec<(String, AskKind, u64)> {
    let state = state();
    by_generation(&state, |pending| pending.requester == requester)
        .into_iter()
        .map(|id| {
            let pending = &state.pending[&id];
            (id, pending.kind, pending.revision)
        })
        .collect()
}

pub(super) fn update(
    requester: &str,
    request_id: &str,
    questions: Option<Vec<AskQuestion>>,
    body: Option<Option<Box<View>>>,
) -> anyhow::Result<u64> {
    let mut state = state();
    let pending = state
        .pending
        .get(request_id)
        .filter(|pending| pending.requester == requester)
        .ok_or_else(|| anyhow::anyhow!("no pending ask with that ID in this session"))?;
    anyhow::ensure!(
        questions.is_none() || pending.kind.is_question(),
        "approval questions and choices cannot be changed"
    );
    let has_fields = validate_card(
        pending.kind,
        questions.as_deref().unwrap_or(&pending.questions),
        body.as_ref()
            .map_or(pending.body.as_deref(), |body| body.as_deref()),
    )?;
    let observe_approval =
        has_fields && pending.kind.is_human_approval() && pending.context_reply.is_none();
    if observe_approval {
        anyhow::ensure!(
            deferred_capacity(&state, requester),
            "wait on an open ask before adding approval fields (limit: 8)"
        );
        let generation = pending.generation;
        let (send, answer) = oneshot::channel();
        state.deferred.insert(
            request_id.to_owned(),
            Deferred {
                requester: requester.to_owned(),
                generation,
                answer,
                observes_approval: true,
            },
        );
        state
            .pending
            .get_mut(request_id)
            .expect("owned approval")
            .context_reply = Some(send);
    }
    let pending = state.pending.get_mut(request_id).expect("owned ask");
    if let Some(questions) = questions {
        pending.questions = questions;
    }
    if let Some(body) = body {
        pending.body = body;
    }
    pending.revision += 1;
    let pending = &state.pending[request_id];
    if let Some(session) = &pending.presented_to {
        for id in &pending.shown_on {
            if let Some(events) =
                client_by_id(&state, *id).and_then(|client| client.events.as_ref())
            {
                let _ = events.send(pending.snapshot(session));
            }
        }
    }
    Ok(pending.revision)
}

pub(super) fn withdraw_ask(
    requester: &str,
    request_id: &str,
    reason: String,
) -> anyhow::Result<()> {
    let mut state = state();
    anyhow::ensure!(
        state
            .pending
            .get(request_id)
            .is_some_and(|pending| pending.requester == requester),
        "no pending ask with that ID in this session"
    );
    let pending = state.pending.remove(request_id).expect("owned ask");
    announce_closed(
        &state,
        &pending,
        &AskClosure::Withdrawn {
            reason: reason.clone(),
        },
        None,
    );
    pending.closed.cancel();
    pending.complete(Err(AskFailure::WithdrawnWithReason(reason)));
    state.deferred.remove(request_id);
    Ok(())
}

/// Withdraw everything `session_id` asked and forget its spawn chain. Called when
/// the session stops, so no card outlives the call that asked it.
pub(crate) fn withdraw(session_id: &str) {
    let withdrawn: Vec<Pending> = {
        let mut state = state();
        state.spawn_chains.remove(session_id);
        state.deferred.retain(|_, ask| ask.requester != session_id);
        let ids = by_generation(&state, |pending| pending.requester == session_id);
        let withdrawn: Vec<Pending> = ids
            .iter()
            .filter_map(|id| state.pending.remove(id))
            .collect();
        for pending in &withdrawn {
            announce_closed(&state, pending, &pending.withdrawal("session"), None);
        }
        withdrawn
    };
    for pending in withdrawn {
        pending.closed.cancel();
    }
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
    presentation_sessions(session_id, &chain).any(|session| {
        state
            .clients
            .get(session)
            .is_some_and(|clients| clients.iter().any(Client::live))
    })
}

/// What a pending ask is, for authority checks on a reply.
pub(crate) fn kind_of(request_id: &str) -> Option<AskKind> {
    state().pending.get(request_id).map(|pending| pending.kind)
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DesktopCapabilities {
    pub applets: bool,
    pub user_response: bool,
}

pub(super) enum DesktopTool {
    Applet,
    UserResponse,
}

pub(super) fn require_desktop(session_id: &str, tool: DesktopTool) -> anyhow::Result<()> {
    let supported = state().clients.get(session_id).is_some_and(|clients| {
        clients.iter().any(|client| {
            client.live()
                && match tool {
                    DesktopTool::Applet => client.desktop.applets,
                    DesktopTool::UserResponse => client.desktop.user_response,
                }
        })
    });
    let name = match tool {
        DesktopTool::Applet => "applet",
        DesktopTool::UserResponse => "user_response",
    };
    anyhow::ensure!(supported, "no Desktop client attached with {name} support");
    Ok(())
}

pub(crate) struct Attachment {
    session_id: String,
    id: u64,
    desktop: DesktopCapabilities,
}

impl Attachment {
    pub(crate) fn session_is(&self, session_id: &str) -> bool {
        self.session_id == session_id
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
            .ok_or(AskAnswerRejection::NotPending)?;
        let response = pending.validate_reply(response)?;
        finish_answer(
            &mut state,
            request_id,
            Ok(response),
            Answerer::Client(Some(self.id)),
        );
        Ok(())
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
            pending.presented_to.as_deref() == Some(self.session_id.as_str())
                && client.can_answer(pending.kind)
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
        match pending.presented_to.as_deref() {
            Some(session) if session == session_id => {
                if owner_ui || !pending.kind.is_owner_approval() {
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
/// an answer is not work to background: the prompt is the turn's, and the
/// native `ask` picker already swallows Alt+B while it is open.
pub(crate) fn has_pending(session_id: &str) -> bool {
    state().pending.values().any(|pending| {
        pending.requester == session_id || pending.presented_to.as_deref() == Some(session_id)
    })
}

/// The newest live client of `session_id`, for requests that are not asks.
pub(crate) fn sender(session_id: &str) -> Option<ClientTx> {
    state()
        .clients
        .get(session_id)?
        .iter()
        .rev()
        .find(|client| client.live())
        .map(|client| client.target.clone())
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
            && !state.deferred.contains_key(&pending.request_id)
    })
    .into_iter()
    .next() else {
        return false;
    };
    finish_answer(&mut state, &request_id, Ok(response), Answerer::Text);
    true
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
#[path = "interactive_tests.rs"]
mod tests;
