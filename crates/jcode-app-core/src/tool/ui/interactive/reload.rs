use super::{AnsweredAsk, AskFailure, AskResponse, Deferred, Entry, NEXT, Pending, State, state};
use crate::protocol::{AskKind, AskQuestion};
use anyhow::{Result, ensure};
use jcode_applet_types::View;
use serde::{Deserialize, Serialize};
use std::{io, path::PathBuf, sync::atomic::Ordering};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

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

#[derive(Clone, Serialize, Deserialize)]
struct Decision {
    requester: String,
    waiter: Waiter,
    reply: Option<Reply>,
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
            },
            checkpointed: false,
            attached: true,
        }
    }

    pub(super) fn record(
        &mut self,
        pending: &Pending,
        response: Result<AskResponse, AskFailure>,
        by: &str,
    ) {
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
    Ok(Some((
        Entry {
            request_id: id.clone(),
            generation: parked.generation,
            withdraw_on_drop: true,
        },
        receiver,
    )))
}

pub(crate) fn has_mcp_replay(session: &str, message: &str, tool_call: &str) -> bool {
    state().parked.values().any(|parked| {
        parked.checkpointed
            && parked.decision.requester == session
            && matches!(&parked.decision.waiter, Waiter::Mcp { call, message_id, .. }
                if call == tool_call && message_id == message)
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

#[derive(Serialize, Deserialize)]
struct OpenCard {
    request_id: String,
    call: String,
    requester: String,
    chain: Vec<String>,
    worker: String,
    questions: Vec<AskQuestion>,
    revision: u64,
    body: Option<Box<View>>,
    #[serde(default)]
    kind: AskKind,
    #[serde(default)]
    mcp_scope: Option<crate::tool::mcp_approval::Scope>,
}

impl From<&Pending> for OpenCard {
    fn from(pending: &Pending) -> Self {
        Self {
            request_id: pending.request_id.clone(),
            call: pending.call.clone(),
            requester: pending.requester.clone(),
            chain: pending.chain.clone(),
            worker: pending.worker.clone(),
            questions: pending.questions.clone(),
            revision: pending.revision,
            body: pending.body.clone(),
            kind: pending.kind,
            mcp_scope: pending.mcp_scope.clone(),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Card {
    Blocking {
        id: String,
        decision: Decision,
        pending: Option<OpenCard>,
    },
    Open(OpenCard),
}

fn path(reload_id: &str) -> Result<PathBuf> {
    ensure!(
        !reload_id.is_empty()
            && reload_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
        "invalid reload ID"
    );
    Ok(crate::storage::jcode_dir()?
        .join("open-card-handoff")
        .join(format!("{reload_id}.json")))
}

/// Hold one lock across the snapshot and exec. A reply is either inside the
/// snapshot or accepted by the restored card, never in the gap between them.
pub(crate) fn exec_with_open_cards(
    reload_id: &str,
    supports_blocking: bool,
    exec: impl FnOnce() -> io::Error,
) -> Result<io::Error> {
    let state = state();
    let mut cards: Vec<_> = super::by_generation(&state, |pending| {
        pending.deferred && !state.parked.contains_key(&pending.request_id)
    })
    .iter()
    .map(|id| Card::Open((&state.pending[id]).into()))
    .collect();
    let mut parked: Vec<_> = state
        .parked
        .iter()
        .filter(|(_, p)| p.checkpointed)
        .collect();
    ensure!(
        supports_blocking || parked.is_empty(),
        "replacement does not support handoff of a blocking owner decision"
    );
    parked.sort_unstable_by_key(|(_, p)| p.generation);
    cards.extend(parked.into_iter().map(|(id, p)| Card::Blocking {
        id: id.clone(),
        decision: p.decision.clone(),
        pending: state.pending.get(id).map(Into::into),
    }));
    let staged = if cards.is_empty() {
        None
    } else {
        let path = path(reload_id)?;
        crate::storage::write_json_secret_sidecar(&path, &cards)?;
        Some(path)
    };
    let error = exec();
    drop(state);
    if let Some(path) = staged
        && let Err(error) = crate::wake_store::remove(&path)
    {
        crate::logging::warn(&format!(
            "Cannot remove uncommitted card handoff: {error:#}"
        ));
    }
    Ok(error)
}

pub(crate) fn restore_open_cards(reload_id: &str) -> Result<()> {
    let path = path(reload_id)?;
    let Some(cards) = crate::rollout_journal::load_json::<Vec<Card>>(&path)? else {
        return Ok(());
    };
    let mut state = state();
    for card in cards {
        let generation = NEXT.fetch_add(1, Ordering::Relaxed);
        let (card, blocking) = match card {
            Card::Open(card) => (Some(card), false),
            Card::Blocking {
                id,
                decision,
                pending,
            } => {
                state.parked.insert(
                    id,
                    ParkedCard {
                        generation,
                        decision,
                        checkpointed: true,
                        attached: false,
                    },
                );
                (pending, true)
            }
        };
        let Some(card) = card else { continue };
        let (answer, receiver) = oneshot::channel();
        let request_id = card.request_id;
        if !blocking {
            state.deferred.insert(
                request_id.clone(),
                Deferred::open(card.requester.clone(), generation, receiver),
            );
        }
        state.pending.insert(
            request_id.clone(),
            Pending {
                generation,
                request_id,
                call: card.call,
                requester: card.requester,
                chain: card.chain,
                worker: card.worker,
                questions: card.questions,
                revision: card.revision,
                body: card.body,
                kind: card.kind,
                direct: None,
                presented_to: None,
                shown_on: Vec::new(),
                deferred: card.kind == AskKind::Question,
                answer,
                context_reply: None,
                mcp_scope: card.mcp_scope,
                closed: CancellationToken::new(),
                opener: None,
            },
        );
    }
    crate::wake_store::remove(&path)
}
