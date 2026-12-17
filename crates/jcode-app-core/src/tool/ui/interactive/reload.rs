use super::ask::{Decision, ParkedCard, Scope};
use super::{Deferred, NEXT, Pending, state};
use crate::protocol::{AskKind, AskQuestion};
use anyhow::{Result, ensure};
use jcode_applet_types::View;
use serde::{Deserialize, Serialize};
use std::{io, path::PathBuf, sync::atomic::Ordering};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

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
    mcp_scope: Option<Scope>,
    #[serde(default)]
    ever_presented: bool,
    #[serde(default)]
    remote: bool,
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
            ever_presented: pending.ever_presented,
            remote: pending.remote.is_some(),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Card {
    Blocking {
        id: String,
        decision: Box<Decision>,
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
        .filter_map(|(id, card)| {
            card.handoff()
                .map(|(generation, decision)| (generation, id, decision))
        })
        .collect();
    ensure!(
        supports_blocking || parked.is_empty(),
        "replacement does not support handoff of a blocking owner decision"
    );
    parked.sort_unstable_by_key(|(generation, _, _)| *generation);
    cards.extend(parked.into_iter().map(|(_, id, decision)| Card::Blocking {
        id: id.clone(),
        decision: Box::new(decision.clone()),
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
                state
                    .parked
                    .insert(id, ParkedCard::restored(generation, *decision));
                (pending, true)
            }
        };
        let Some(card) = card else { continue };
        // The owner stopped this session before the restart. Its old card is not
        // a pending question anymore: nothing may answer it or run on its behalf.
        if crate::turn_activity::session_is_stopped(&card.requester) {
            state.parked.remove(&card.request_id);
            continue;
        }
        let (answer, receiver) = oneshot::channel();
        let request_id = card.request_id;
        let remote_card = card.remote;
        if !blocking {
            let deferred = if remote_card {
                Deferred::open_remote(card.requester.clone(), generation, receiver)
            } else {
                Deferred::open(card.requester.clone(), generation, receiver)
            };
            state.deferred.insert(request_id.clone(), deferred);
        }
        state.pending.insert(
            request_id.clone(),
            Pending {
                generation,
                request_id: request_id.clone(),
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
                ever_presented: card.ever_presented,
                shown_on: Vec::new(),
                deferred: card.kind == AskKind::Question,
                answer,
                context_reply: None,
                mcp_scope: card.mcp_scope,
                closed: CancellationToken::new(),
                opener: None,
                remote: remote_card.then(super::remote::RemoteCard::hidden),
            },
        );
        if remote_card {
            match crate::server::harness_listener::federation::restored_remote_approval(&request_id)
            {
                Some(mapped) => {
                    super::remote::spawn_remote_bridge(&request_id, generation, mapped);
                }
                None => crate::logging::warn(&format!(
                    "restored remote approval {request_id} has no federation bridge"
                )),
            }
        }
    }
    crate::wake_store::remove(&path)
}
