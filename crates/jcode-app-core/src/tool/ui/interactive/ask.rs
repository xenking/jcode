//! The deferred and blocking ask lifecycle: registration, waiting, updates,
//! and withdrawal. The client registry and card presentation stay in the
//! parent module.

use super::*;

#[derive(Clone)]
pub(crate) struct AnsweredAsk {
    pub questions: Vec<AskQuestion>,
    pub response: AskResponse,
}

type AnswerRx = oneshot::Receiver<Result<AnsweredAsk, AskFailure>>;

pub(super) struct Deferred {
    pub(super) requester: String,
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
    Ok(register(request, body, true, None)
        .await?
        .0
        .request_id
        .clone())
}

pub(super) async fn register(
    request: AskRequest,
    body: Option<Box<View>>,
    deferred: bool,
    mcp_scope: Option<crate::tool::mcp_approval::Scope>,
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
            let Some(answer) = answer_rx.take() else {
                return Err(AskFailure::Invalid(
                    "an open ask must register an answer receiver".into(),
                ));
            };
            state.deferred.insert(
                request_id.clone(),
                Deferred {
                    requester: requester.clone(),
                    generation,
                    answer,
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

pub(super) async fn wait_for_answer(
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

pub(crate) async fn wait(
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
        state
            .deferred
            .remove(&request_id)
            .ok_or_else(|| AskFailure::Invalid("no open ask with that ID in this session".into()))?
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

pub(crate) fn owned_pending(requester: &str) -> Vec<(String, AskKind, u64)> {
    let state = state();
    by_generation(&state, |pending| pending.requester == requester)
        .into_iter()
        .map(|id| {
            let pending = &state.pending[&id];
            (id, pending.kind, pending.revision)
        })
        .collect()
}

pub(crate) fn update(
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
            {
                if events.send(pending.snapshot(session)).is_err() {
                    // The client went away; the ask stays pending for the next one.
                    continue;
                }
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
    let mut state = state();
    anyhow::ensure!(
        state
            .pending
            .get(request_id)
            .is_some_and(|pending| pending.requester == requester),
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
    pending.complete(Err(AskFailure::WithdrawnWithReason(reason)));
    state.deferred.remove(request_id);
    Ok(())
}
