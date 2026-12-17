//! The deferred and blocking ask lifecycle: registration, waiting, updates,
//! and withdrawal. The client registry and card presentation stay in the
//! parent module.

use super::*;
use crate::mcp::approvals::{self, Grant};
use crate::server::harness_listener::federation as fed;
use anyhow::{Result, ensure};
use jcode_tool_core::McpApprovalRequest;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub(crate) async fn prepare_question(
    request: AskRequest,
) -> Result<impl Future<Output = Result<AskResponse, AskFailure>> + use<>, AskFailure> {
    let answer = prepare_ask(request, None, None).await?;
    Ok(async move { Ok(answer.await?.response) })
}

/// Register an ask and hand its waiter to the caller.
pub(in crate::tool) async fn prepare_ask(
    request: AskRequest,
    body: Option<Box<View>>,
    mcp_scope: Option<Scope>,
) -> Result<impl Future<Output = Result<AnsweredAsk, AskFailure>> + use<>, AskFailure> {
    let call = request.call.clone();
    prepare(request, body, mcp_scope, call, None).await
}

pub(in crate::tool) async fn prepare_mcp_ask(
    request: AskRequest,
    body: Box<View>,
    ctx: &crate::tool::ToolContext,
    approval: &jcode_tool_core::McpApprovalRequest,
) -> Result<impl Future<Output = Result<AnsweredAsk, AskFailure>> + use<>, AskFailure> {
    let replayable = MCP_CHECKPOINTABLE.try_with(|_| ()).is_ok()
        && ctx.execution_mode == crate::tool::ToolExecutionMode::AgentTurn
        && ctx.root_invocation_id() == ctx.tool_call_id;
    let call = if replayable {
        ctx.tool_call_id.clone()
    } else {
        request.call.clone()
    };
    let waiter = replayable.then(|| Waiter::Mcp {
        call: call.clone(),
        message_id: ctx.message_id.clone(),
        request: serde_json::json!({
            "server": approval.server, "tool": approval.tool, "arguments": approval.arguments,
                "project_dir": approval.project_dir, "every_time": approval.every_time,
                "server_fingerprint": approval.server_fingerprint,
        }),
    });
    let scope = Some(Scope::from(approval));
    prepare(request, Some(body), scope, call, waiter).await
}

async fn prepare(
    request: AskRequest,
    body: Option<Box<View>>,
    mcp_scope: Option<Scope>,
    call: String,
    waiter: Option<Waiter>,
) -> Result<Pin<Box<dyn Future<Output = Result<AnsweredAsk, AskFailure>> + Send>>, AskFailure> {
    if let Some(route) = fed::approval_route_for_ask(&request.requester, request.kind)? {
        validate_card(request.kind, &request.questions, body.as_deref())
            .map_err(|error| AskFailure::Invalid(error.to_string()))?;
        let requester = request.requester.clone();
        let call = call.clone();
        if let Some(scope) = &mcp_scope
            && scope.already_granted(&requester)
        {
            let questions = request.questions;
            return Ok(Box::pin(std::future::ready(Ok(AnsweredAsk {
                questions,
                response: covered_reply(0, None),
                by: "a saved grant".into(),
            }))));
        }
        let parks_turn = request.parks_turn;
        let questions = request.questions.clone();
        let kind = request.kind;
        let info = spawn_info(&requester).await;
        let worker = worker_name(&requester, info.label.as_deref());
        let chain = request.chain.unwrap_or(info.ancestors);
        let (approval, mapped) =
            fed::raise_remote_approval(route, kind, questions.clone(), body.clone())?;
        let (entry, answer_rx) = register_remote(
            requester.clone(),
            call.clone(),
            questions,
            body,
            kind,
            worker,
            chain,
            mcp_scope,
            waiter,
            false,
            approval,
        )?;
        let answer_rx = answer_rx.ok_or_else(|| {
            AskFailure::Invalid("a blocking ask must register an answer receiver".into())
        })?;
        remote::spawn_remote_bridge(&entry.request_id, entry.generation, mapped);
        return Ok(Box::pin(async move {
            wait_for_answer(entry, answer_rx, &requester, &call, None, parks_turn).await
        }));
    }
    let (requester, attach_wait, parks_turn) = (
        request.requester.clone(),
        request.attach_wait,
        request.parks_turn,
    );
    let restored = if let Some(waiter) = &waiter {
        reattach(&mut state(), &requester, waiter, None)?
    } else {
        None
    };
    let (entry, answer_rx) = if let Some(restored) = restored {
        restored
    } else {
        let (entry, receiver) = register(request, body, false, mcp_scope, None, waiter).await?;
        let receiver = receiver.ok_or_else(|| {
            AskFailure::Invalid("a blocking ask must register an answer receiver".into())
        })?;
        (entry, receiver)
    };
    Ok(Box::pin(async move {
        let parks_turn = parks_turn && entry.withdraw_on_drop;
        wait_for_answer(entry, answer_rx, &requester, &call, attach_wait, parks_turn).await
    }))
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct AnsweredAsk {
    pub questions: Vec<AskQuestion>,
    pub response: AskResponse,
    /// Where the person answered, as a noun phrase.
    pub by: String,
}

pub(crate) type AnswerRx = oneshot::Receiver<Result<AnsweredAsk, AskFailure>>;

pub(super) struct Deferred {
    pub(super) requester: String,
    generation: u64,
    answer: AnswerRx,
    observes_approval: bool,
    pub(super) remote: bool,
}

impl Deferred {
    pub(super) fn open(requester: String, generation: u64, answer: AnswerRx) -> Self {
        Self {
            requester,
            generation,
            answer,
            observes_approval: false,
            remote: false,
        }
    }

    pub(super) fn open_remote(requester: String, generation: u64, answer: AnswerRx) -> Self {
        Self {
            remote: true,
            ..Self::open(requester, generation, answer)
        }
    }
}

fn deferred_capacity(state: &State, requester: &str) -> bool {
    state
        .deferred
        .values()
        .filter(|ask| ask.requester == requester)
        .count()
        < 8
}

pub(crate) async fn ask_with_body(
    request: AskRequest,
    body: Option<Box<View>>,
) -> Result<AnsweredAsk, AskFailure> {
    prepare_ask(request, body, None).await?.await
}

pub(crate) async fn open(
    request: AskRequest,
    body: Option<Box<View>>,
) -> Result<String, AskFailure> {
    if let Some(route) = fed::approval_route_for_ask(&request.requester, request.kind)? {
        validate_card(request.kind, &request.questions, body.as_deref())
            .map_err(|error| AskFailure::Invalid(error.to_string()))?;
        if !deferred_capacity(&state(), &request.requester) {
            return Err(AskFailure::Invalid(
                "wait on or withdraw an open ask before opening another (limit: 8)".into(),
            ));
        }
        let questions = request.questions.clone();
        let kind = request.kind;
        let info = spawn_info(&request.requester).await;
        let worker = worker_name(&request.requester, info.label.as_deref());
        let chain = request.chain.unwrap_or(info.ancestors);
        let (approval, mapped) =
            fed::raise_remote_approval(route, kind, questions.clone(), body.clone())?;
        let (entry, _) = register_remote(
            request.requester.clone(),
            request.call.clone(),
            questions,
            body,
            kind,
            worker,
            chain,
            None,
            None,
            true,
            approval,
        )?;
        let request_id = entry.request_id.clone();
        remote::spawn_remote_bridge(&request_id, entry.generation, mapped);
        return Ok(request_id);
    }
    Ok(register(request, body, true, None, None, None)
        .await?
        .0
        .request_id
        .clone())
}

/// What [`open_client`] did.
pub(crate) struct ClientAskOpened {
    pub request_id: String,
    pub revision: u64,
    /// The waiter for a new ask; `None` when the key was already open, whose
    /// first opener still holds it.
    pub answer: Option<AnswerRx>,
}

/// The registry id of a client-opened ask: one per key per session.
fn client_ask_id(session_id: &str, key: &str) -> String {
    format!("client-ask:{session_id}:{key}")
}

/// Put a client's ask in front of a person in `session_id`, on the same card
/// path as the agent's `ask` tool but with no tool call and no turn. Opening
/// a key that is still open changes nothing and returns that ask.
pub(crate) async fn open_client(
    session_id: &str,
    opener: AskOpener,
    questions: Vec<AskQuestion>,
    body: Option<Box<View>>,
) -> Result<ClientAskOpened, AskFailure> {
    opener.validate().map_err(AskFailure::Invalid)?;
    if !questions.is_empty() {
        crate::protocol::validate_ask_questions(&questions).map_err(AskFailure::Invalid)?;
        if questions.iter().any(|q| q.approval.is_some()) {
            return Err(AskFailure::Invalid(
                "a client ask cannot carry a tool approval".into(),
            ));
        }
    }
    let request_id = client_ask_id(session_id, &opener.key);
    if let Some(pending) = state().pending.get(&request_id) {
        return Ok(ClientAskOpened {
            request_id,
            revision: pending.revision,
            answer: None,
        });
    }
    let request = AskRequest {
        requester: session_id.to_owned(),
        call: format!("client:{}", opener.key),
        questions,
        kind: AskKind::Question,
        chain: None,
        direct: None,
        attach_wait: None,
        parks_turn: false,
    };
    let (entry, answer) = register(request, body, false, None, Some(opener), None).await?;
    let revision = state()
        .pending
        .get(&entry.request_id)
        .map_or(0, |pending| pending.revision);
    Ok(ClientAskOpened {
        request_id: entry.request_id.clone(),
        revision,
        answer,
    })
}

/// The asks clients opened in `session_id` that still wait, oldest first.
pub(crate) fn list_client(session_id: &str) -> Vec<crate::protocol::OpenClientAsk> {
    let state = state();
    by_generation(&state, |pending| {
        pending.requester == session_id && pending.opener.is_some()
    })
    .into_iter()
    .filter_map(|id| {
        let pending = &state.pending[&id];
        Some(crate::protocol::OpenClientAsk {
            request_id: id.clone(),
            opened_by: pending.opener.clone()?,
            revision: pending.revision,
            questions: pending.questions.clone(),
        })
    })
    .collect()
}

pub(super) async fn register(
    request: AskRequest,
    body: Option<Box<View>>,
    deferred: bool,
    mcp_scope: Option<Scope>,
    opener: Option<AskOpener>,
    waiter: Option<Waiter>,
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
    let coordinators = if kind.is_question() && opener.is_none() {
        chain
            .iter()
            .enumerate()
            .filter(|(index, _)| *index == 0 || *index + 1 == chain.len())
            .map(|(_, session)| session.clone())
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let generation = NEXT.fetch_add(1, Ordering::Relaxed);
    let request_id = match &opener {
        Some(opener) => client_ask_id(&requester, &opener.key),
        None if deferred => crate::id::new_id("ask"),
        None => format!("ask-{call}"),
    };
    let (answer_tx, answer_rx) = oneshot::channel();
    let mut answer_rx = Some(answer_rx);
    {
        let mut state = state();
        // Two opens of one key race only to the first; the second returns it.
        if opener.is_some()
            && let Some(existing) = state.pending.get(&request_id)
        {
            let generation = existing.generation;
            return Ok((
                Entry {
                    request_id,
                    generation,
                    withdraw_on_drop: false,
                    remote: false,
                },
                None,
            ));
        }
        if mcp_scope
            .as_ref()
            .is_some_and(|scope| scope.already_granted(&requester))
        {
            answer_tx
                .send(Ok(AnsweredAsk {
                    questions,
                    response: covered_reply(0, None),
                    by: "a saved grant".into(),
                }))
                .map_err(|_| AskFailure::Withdrawn)?;
            return Ok((
                Entry {
                    request_id,
                    generation,
                    withdraw_on_drop: false,
                    remote: false,
                },
                answer_rx,
            ));
        }
        if deferred {
            if !deferred_capacity(&state, &requester) {
                return Err(AskFailure::Invalid(
                    "wait on or withdraw an open ask before opening another (limit: 8)".into(),
                ));
            }
            let Some(answer) = answer_rx.take() else {
                return Err(AskFailure::Invalid(
                    "an open ask must register an answer receiver".into(),
                ));
            };
            state.deferred.insert(
                request_id.clone(),
                Deferred::open(requester.clone(), generation, answer),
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
                ever_presented: false,
                shown_on: Vec::new(),
                deferred,
                answer: answer_tx,
                context_reply: None,
                mcp_scope,
                closed: CancellationToken::new(),
                opener: opener.clone(),
                remote: None,
            },
        );
        if let Some(waiter) = waiter {
            state.parked.insert(
                request_id.clone(),
                ParkedCard::bind(generation, requester.clone(), waiter),
            );
        }
        if let Some(previous) = previous {
            previous.closed.cancel();
        }
        present(&mut state, &request_id);
    }
    for session_id in coordinators {
        crate::bus::Bus::global().publish(crate::bus::BusEvent::SwarmOwnerAskOpened {
            session_id,
            worker_session_id: requester.clone(),
            request_id: request_id.clone(),
        });
    }
    let entry = Entry {
        request_id: request_id.clone(),
        generation,
        // A client ask outlives the request that opened it.
        withdraw_on_drop: !deferred && opener.is_none(),
        remote: false,
    };
    Ok((entry, answer_rx))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn register_remote(
    requester: String,
    call: String,
    questions: Vec<AskQuestion>,
    body: Option<Box<View>>,
    kind: AskKind,
    worker: String,
    chain: Vec<String>,
    mcp_scope: Option<Scope>,
    waiter: Option<Waiter>,
    deferred: bool,
    approval: jcode_federation_types::approval::ApprovalId,
) -> Result<(Entry, Option<AnswerRx>), AskFailure> {
    let generation = NEXT.fetch_add(1, Ordering::Relaxed);
    let request_id = if deferred {
        format!("remote-deferred-{}", approval.0)
    } else {
        format!("remote-blocking-{}", approval.0)
    };
    let (answer_tx, answer_rx) = oneshot::channel();
    let (returned, deferred_rx) = if deferred {
        (None, Some(answer_rx))
    } else {
        (Some(answer_rx), None)
    };
    {
        let mut state = state();
        if let Some(rx) = deferred_rx {
            state.deferred.insert(
                request_id.clone(),
                Deferred::open_remote(requester.clone(), generation, rx),
            );
        }
        state.pending.insert(
            request_id.clone(),
            Pending {
                generation,
                request_id: request_id.clone(),
                call,
                requester: requester.clone(),
                chain,
                worker,
                questions,
                revision: 0,
                body,
                kind,
                direct: None,
                presented_to: None,
                ever_presented: false,
                shown_on: Vec::new(),
                deferred,
                answer: answer_tx,
                context_reply: None,
                mcp_scope,
                closed: CancellationToken::new(),
                opener: None,
                remote: Some(remote::RemoteCard::hidden()),
            },
        );
        if let Some(waiter) = waiter {
            state.parked.insert(
                request_id.clone(),
                ParkedCard::bind(generation, requester, waiter),
            );
        }
    }
    Ok((
        Entry {
            request_id,
            generation,
            withdraw_on_drop: !deferred,
            remote: true,
        },
        returned,
    ))
}

pub(super) async fn wait_for_answer(
    mut entry: Entry,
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
                    pending.generation == entry.generation && !pending.ever_presented
                });
            if unshown {
                return Err(AskFailure::NoClient);
            }
        }
        answer_rx.await.map_err(|_| AskFailure::Withdrawn)?
    };
    let result = if parks_turn {
        crate::turn_activity::global()
            .wait_for_ask(requester, call, wait)
            .await
    } else {
        wait.await
    };
    complete(&mut state(), &entry.request_id, entry.generation);
    if result.is_ok() || entry.remote {
        entry.withdraw_on_drop = false;
    }
    result
}

pub(crate) async fn wait(
    requester: &str,
    call: &str,
    request_id: String,
) -> Result<AnsweredAsk, AskFailure> {
    let (entry, receiver, parks_turn) = {
        let mut state = state();
        let waiter = Waiter::Ask { call: call.into() };
        if let Some((entry, receiver)) =
            reattach(&mut state, requester, &waiter, Some(&request_id))?
        {
            (entry, receiver, true)
        } else {
            let deferred = match state.deferred.entry(request_id.clone()) {
                std::collections::hash_map::Entry::Occupied(entry)
                    if entry.get().requester == requester => entry.remove(),
                _ => return Err(AskFailure::Invalid(
                    "No open ask with that ID in this session. Use ask action=list to find pending IDs; wait can only consume an answer once.".into(),
                )),
            };
            if !deferred.observes_approval && state.pending.contains_key(&request_id) {
                state.parked.insert(
                    request_id.clone(),
                    ParkedCard::bind(deferred.generation, requester.into(), waiter),
                );
            }
            (
                Entry {
                    request_id,
                    generation: deferred.generation,
                    withdraw_on_drop: !deferred.observes_approval,
                    remote: deferred.remote,
                },
                deferred.answer,
                !deferred.observes_approval,
            )
        }
    };
    wait_for_answer(entry, receiver, requester, call, None, parks_turn).await
}

pub(crate) fn pending_for(session_id: &str) -> Vec<(String, AskKind, u64, String)> {
    let state = state();
    let mut asks: Vec<_> = by_generation(&state, |pending| {
        pending.opener.is_none()
            && (pending.requester == session_id || worker_question_for(pending, session_id))
    })
    .into_iter()
    .map(|id| {
        let pending = &state.pending[&id];
        (
            id,
            pending.kind,
            pending.revision,
            pending.requester.clone(),
        )
    })
    .collect();
    for (id, deferred) in &state.deferred {
        if deferred.requester == session_id && deferred.remote {
            asks.push((id.clone(), AskKind::Question, 0, session_id.to_owned()));
        }
    }
    asks
}

fn worker_question_for(pending: &Pending, session_id: &str) -> bool {
    pending.kind.is_question()
        && pending.opener.is_none()
        && pending.remote.is_none()
        && pending.chain.iter().any(|ancestor| ancestor == session_id)
}

pub(crate) fn worker_question_ids(worker: &str, coordinator: &str) -> Vec<String> {
    by_generation(&state(), |pending| {
        pending.requester == worker && worker_question_for(pending, coordinator)
    })
}

pub(crate) fn update(
    requester: &str,
    request_id: &str,
    questions: Option<Vec<AskQuestion>>,
    body: Option<Option<Box<View>>>,
) -> anyhow::Result<u64> {
    update_owned(requester, request_id, questions, body, false)
}

/// [`update`] for an ask a client opened in `session_id`.
pub(crate) fn update_client(
    session_id: &str,
    request_id: &str,
    questions: Option<Vec<AskQuestion>>,
    body: Option<Option<Box<View>>>,
) -> anyhow::Result<u64> {
    if let Some(questions) = &questions {
        crate::protocol::validate_ask_questions(questions).map_err(|e| anyhow::anyhow!(e))?;
    }
    update_owned(session_id, request_id, questions, body, true)
}

fn update_owned(
    requester: &str,
    request_id: &str,
    questions: Option<Vec<AskQuestion>>,
    body: Option<Option<Box<View>>>,
    client: bool,
) -> anyhow::Result<u64> {
    let mut state = state();
    let remote_deferred = state
        .deferred
        .get(request_id)
        .is_some_and(|deferred| deferred.requester == requester && deferred.remote);
    let remote_pending = state
        .pending
        .get(request_id)
        .is_some_and(|pending| pending.requester == requester && pending.remote.is_some());
    if remote_deferred || remote_pending {
        anyhow::bail!("a remote approval card cannot be updated; withdraw it and open a new card");
    }
    let pending = state
        .pending
        .get(request_id)
        .filter(|pending| pending.requester == requester && pending.opener.is_some() == client)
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
                remote: false,
            },
        );
        let Some(pending) = state.pending.get_mut(request_id) else {
            return Err(anyhow::anyhow!(
                "no pending ask with that ID in this session"
            ));
        };
        pending.context_reply = Some(send);
    }
    let Some(pending) = state.pending.get_mut(request_id) else {
        return Err(anyhow::anyhow!(
            "no pending ask with that ID in this session"
        ));
    };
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
                && events.send(pending.snapshot(session)).is_err()
            {
                // The client went away; the ask stays pending for the next one.
                continue;
            }
        }
    }
    Ok(pending.revision)
}

pub(crate) fn withdraw_ask(
    requester: &str,
    request_id: &str,
    reason: String,
) -> anyhow::Result<()> {
    withdraw_owned(requester, request_id, reason, false)
}

/// [`withdraw_ask`] for an ask a client opened in `session_id`.
pub(crate) fn withdraw_client(
    session_id: &str,
    request_id: &str,
    reason: String,
) -> anyhow::Result<()> {
    withdraw_owned(session_id, request_id, reason, true)
}

fn withdraw_owned(
    requester: &str,
    request_id: &str,
    reason: String,
    client: bool,
) -> anyhow::Result<()> {
    let mut state = state();
    let remote_deferred = state
        .deferred
        .get(request_id)
        .is_some_and(|deferred| deferred.requester == requester && deferred.remote);
    let remote_pending = state
        .pending
        .get(request_id)
        .is_some_and(|pending| pending.requester == requester && pending.remote.is_some());
    if !client && (remote_deferred || remote_pending) {
        state.deferred.remove(request_id);
        remote::withdraw_request(request_id, &reason);
        if !state.pending.contains_key(request_id) {
            return Ok(());
        }
    }
    anyhow::ensure!(
        state.pending.get(request_id).is_some_and(
            |pending| pending.requester == requester && pending.opener.is_some() == client
        ),
        "no pending ask with that ID in this session"
    );
    let Some(pending) = state.pending.remove(request_id) else {
        return Err(anyhow::anyhow!(
            "no pending ask with that ID in this session"
        ));
    };
    announce_closed(
        &state,
        &pending,
        &AskClosure::Withdrawn {
            reason: reason.clone(),
        },
        None,
    );
    pending.closed.cancel();
    pending.complete(Err(AskFailure::WithdrawnWithReason(reason)), "");
    state.deferred.remove(request_id);
    Ok(())
}

tokio::task_local! { pub(crate) static MCP_CHECKPOINTABLE: (); }

/// What the user chose. Only the exact option labels the card offers count;
/// anything else, including a free-text answer, is a denial.
pub(in crate::tool) fn mcp_decision(response: &AskResponse) -> ApprovalChoice {
    let Some(answers) = &response.answers else {
        return ApprovalChoice::Deny;
    };
    match answers.as_slice() {
        [answer] if answer.other.is_none() => match answer.selected.as_slice() {
            [choice] => ApprovalChoice::from_label(choice).unwrap_or(ApprovalChoice::Deny),
            _ => ApprovalChoice::Deny,
        },
        _ => ApprovalChoice::Deny,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Scope {
    pub project_dir: Option<PathBuf>,
    pub server: String,
    pub tool: String,
    /// The server decides per call (`approval = "server"`). Such a scope takes
    /// only a session grant, never a saved "always allow", and a grant for it
    /// never covers the same tool under another policy.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub server_gated: bool,
}

impl From<&McpApprovalRequest> for Scope {
    fn from(request: &McpApprovalRequest) -> Self {
        Self {
            project_dir: request.project_dir.clone(),
            server: request.server.clone(),
            tool: request.tool.clone(),
            server_gated: request.every_time,
        }
    }
}

impl Scope {
    fn session_path(session: &str) -> Result<PathBuf> {
        anyhow::ensure!(
            !session.is_empty()
                && session
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
            "invalid session ID for approval grant"
        );
        Ok(crate::session::session_path(session)?.with_extension("mcp-session-grants"))
    }

    fn session_grants(path: &std::path::Path) -> Result<Vec<Self>> {
        match std::fs::read(path) {
            Ok(raw) => Ok(serde_json::from_slice(&raw)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn already_granted(&self, session: &str) -> bool {
        Self::session_path(session)
            .and_then(|path| Self::session_grants(&path))
            .is_ok_and(|grants| grants.contains(self))
            || approvals::locate(self.project_dir.as_deref(), &self.server).is_some_and(|located| {
                use crate::mcp::McpApproval;
                located.config.approval == McpApproval::Annotations
                    && located
                        .config
                        .approve_free
                        .iter()
                        .any(|tool| tool == &self.tool || tool == approvals::ALL_TOOLS)
            })
    }

    pub fn save(&self, session: &str, choice: ApprovalChoice) -> Result<()> {
        match choice {
            ApprovalChoice::AllowForSession => {
                let path = Self::session_path(session)?;
                let mut grants = Self::session_grants(&path)?;
                if !grants.contains(self) {
                    grants.push(self.clone());
                    crate::storage::write_bytes(&path, &serde_json::to_vec(&grants)?)?;
                }
            }
            // A server-gated call is never freed for good: the server keeps the
            // last word in every later session.
            ApprovalChoice::AlwaysAllowTool | ApprovalChoice::AlwaysAllowServer
                if self.server_gated => {}
            ApprovalChoice::AlwaysAllowTool | ApprovalChoice::AlwaysAllowServer => {
                let grant = if choice == ApprovalChoice::AlwaysAllowTool {
                    Grant::Tool(&self.tool)
                } else {
                    Grant::Server
                };
                approvals::grant(self.project_dir.as_deref(), &self.server, grant)?;
            }
            _ => {}
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) enum Waiter {
    Ask {
        call: String,
    },
    Mcp {
        call: String,
        message_id: String,
        request: serde_json::Value,
    },
}

impl Waiter {
    fn call(&self) -> &str {
        match self {
            Self::Ask { call } | Self::Mcp { call, .. } => call,
        }
    }
}

type Reply = Result<AnsweredAsk, AskFailure>;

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

pub(super) fn apply_saved_grant(
    state: &mut State,
    pending: &Pending,
    response: Result<AskResponse, AskFailure>,
    closure: &AskClosure,
    by: &str,
) -> (Result<AskResponse, AskFailure>, Option<SavedGrant>) {
    let (Some(scope), Ok(answer)) = (&pending.mcp_scope, &response) else {
        return (response, None);
    };
    let Some(grant) = SavedGrant::from_choice(mcp_decision(answer)) else {
        return (response, None);
    };
    let choice = grant.choice();
    // A server-gated card offers no "always allow": such an answer saves
    // nothing and covers no other card (the call itself is denied later).
    if scope.server_gated && choice != ApprovalChoice::AllowForSession {
        return (response, None);
    }
    if let Err(error) = scope.save(&pending.requester, choice) {
        let mut message = format!(
            "MCP tool '{}' on server '{}' was not run: the grant could not be saved ({error:#}). Answer \"Allow once\" to run it once.",
            scope.tool, scope.server
        );
        append_approval_note(&mut message, answer.approval_note());
        return (Err(AskFailure::ApprovalNotSaved(message)), None);
    }
    let ids = by_generation(state, |other| {
        other.mcp_scope.as_ref().is_some_and(|candidate| {
            candidate.project_dir == scope.project_dir
                && candidate.server == scope.server
                && candidate.server_gated == scope.server_gated
                && (choice == ApprovalChoice::AlwaysAllowServer || candidate.tool == scope.tool)
                && (choice != ApprovalChoice::AllowForSession
                    || other.requester == pending.requester)
        })
    });
    for id in ids {
        let Some(other) = state.pending.remove(&id) else {
            continue;
        };
        let remote_id = other.remote.is_some().then(|| other.request_id.clone());
        let resolved = covered_reply(other.revision, answer.approval_note());
        close_answer(
            state,
            other,
            Ok(resolved),
            closure,
            None,
            (by, Some(grant)),
            None,
        );
        if let Some(request_id) = remote_id {
            remote::withdraw_covered(&request_id);
        }
    }
    (response, Some(grant))
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) enum SavedGrant {
    Session,
    Tool,
    Server,
}

impl SavedGrant {
    pub(super) fn from_choice(choice: ApprovalChoice) -> Option<Self> {
        match choice {
            ApprovalChoice::AllowForSession => Some(Self::Session),
            ApprovalChoice::AlwaysAllowTool => Some(Self::Tool),
            ApprovalChoice::AlwaysAllowServer => Some(Self::Server),
            _ => None,
        }
    }

    pub(super) fn choice(self) -> ApprovalChoice {
        match self {
            Self::Session => ApprovalChoice::AllowForSession,
            Self::Tool => ApprovalChoice::AlwaysAllowTool,
            Self::Server => ApprovalChoice::AlwaysAllowServer,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Decision {
    requester: String,
    waiter: Waiter,
    reply: Option<Reply>,
    #[serde(default)]
    saved_grant: Option<SavedGrant>,
}

pub(super) struct ParkedCard {
    generation: u64,
    decision: Decision,
    // A checkpoint detaches the current waiter without withdrawing the card.
    checkpointed: bool,
    attached: bool,
}

impl ParkedCard {
    pub(super) fn bind(generation: u64, requester: String, waiter: Waiter) -> Self {
        Self {
            generation,
            decision: Decision {
                requester,
                waiter,
                reply: None,
                saved_grant: None,
            },
            checkpointed: false,
            attached: true,
        }
    }

    pub(super) fn restored(generation: u64, decision: Decision) -> Self {
        Self {
            generation,
            decision,
            checkpointed: true,
            attached: false,
        }
    }

    pub(super) fn handoff(&self) -> Option<(u64, &Decision)> {
        self.checkpointed
            .then_some((self.generation, &self.decision))
    }

    pub(super) fn record(
        &mut self,
        pending: &Pending,
        response: Result<AskResponse, AskFailure>,
        by: &str,
        saved_grant: Option<SavedGrant>,
    ) {
        self.decision.saved_grant = saved_grant;
        self.decision.reply = Some(response.map(|response| AnsweredAsk {
            questions: pending.questions.clone(),
            response,
            by: by.into(),
        }));
    }
}

pub(super) fn detach(state: &mut State, request_id: &str, generation: u64) -> bool {
    let Some(parked) = state
        .parked
        .get_mut(request_id)
        .filter(|p| p.generation == generation)
    else {
        return false;
    };
    if parked.checkpointed {
        parked.attached = false;
        true
    } else {
        state.parked.remove(request_id);
        false
    }
}

pub(super) fn withdraw_session(state: &mut State, session_id: &str) {
    state
        .parked
        .retain(|_, card| card.decision.requester != session_id);
}

pub(super) fn complete(state: &mut State, request_id: &str, generation: u64) {
    if state
        .parked
        .get(request_id)
        .is_some_and(|p| p.generation == generation)
    {
        state.parked.remove(request_id);
    }
}

pub(super) fn reattach(
    state: &mut State,
    requester: &str,
    waiter: &Waiter,
    request_id: Option<&str>,
) -> Result<Option<(Entry, super::AnswerRx)>, AskFailure> {
    let found = state.parked.iter_mut().find(|(id, parked)| {
        request_id.is_none_or(|requested| requested == *id)
            && parked.checkpointed
            && parked.decision.requester == requester
            && parked.decision.waiter.call() == waiter.call()
    });
    let Some((id, parked)) = found else {
        return Ok(None);
    };
    if parked.attached || parked.decision.waiter != *waiter {
        return Err(AskFailure::Invalid(
            "the restored decision does not match this waiter".into(),
        ));
    }
    let (answer, receiver) = oneshot::channel();
    if let Some(reply) = &parked.decision.reply {
        answer
            .send(reply.clone())
            .map_err(|_| AskFailure::Withdrawn)?;
    } else if let Some(pending) = state.pending.get_mut(id) {
        pending.answer = answer;
    } else {
        return Err(AskFailure::Withdrawn);
    }
    parked.attached = true;
    parked.checkpointed = false;
    let remote = state
        .pending
        .get(id)
        .is_some_and(|pending| pending.remote.is_some());
    Ok(Some((
        Entry {
            request_id: id.clone(),
            generation: parked.generation,
            withdraw_on_drop: true,
            remote,
        },
        receiver,
    )))
}

pub(crate) fn mcp_replay_probe(
    session: &str,
    message: &str,
    tool_call: &str,
) -> Option<jcode_tool_core::McpApprovalProbe> {
    use jcode_tool_core::McpApprovalProbe;
    let state = state();
    let parked = state.parked.values().find(|parked| {
        parked.checkpointed
            && parked.decision.requester == session
            && matches!(&parked.decision.waiter, Waiter::Mcp { call, message_id, .. }
                if call == tool_call && message_id == message)
    })?;
    Some(match parked.decision.saved_grant {
        Some(SavedGrant::Tool) => McpApprovalProbe::SavedToolGrant,
        Some(SavedGrant::Server) => McpApprovalProbe::SavedServerGrant,
        Some(SavedGrant::Session) | None => McpApprovalProbe::Current,
    })
}

pub(crate) fn checkpoint_cards(parked_calls: &[(String, String)], supported: bool) -> Result<()> {
    let mut state = state();
    let selected = state.parked.values_mut().filter(|p| {
        p.checkpointed
            || parked_calls.iter().any(|(session, call)| {
                p.decision.requester == *session && p.decision.waiter.call() == call
            })
    });
    for parked in selected {
        ensure!(
            supported,
            "replacement does not support handoff of a blocking owner decision"
        );
        parked.checkpointed = true;
    }
    Ok(())
}
