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

/// Freeze card mutations through the exec call. There is no await under the
/// registry lock. An answer that won the lock first is handled by its own
/// durable receipt, not copied back as an unanswered card.
pub(crate) fn exec_with_open_cards(
    reload_id: &str,
    exec: impl FnOnce() -> io::Error,
) -> Result<io::Error> {
    let state = state();
    let cards: Vec<_> = super::by_generation(&state, |pending| pending.deferred)
        .into_iter()
        .filter_map(|id| state.pending.get(&id))
        .map(|pending| OpenCard {
            request_id: pending.request_id.clone(),
            call: pending.call.clone(),
            requester: pending.requester.clone(),
            chain: pending.chain.clone(),
            worker: pending.worker.clone(),
            questions: pending.questions.clone(),
            revision: pending.revision,
            body: pending.body.clone(),
        })
        .collect();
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
            "Cannot remove uncommitted open-card handoff: {error:#}"
        ));
    }
    Ok(error)
}

pub(crate) fn restore_open_cards(reload_id: &str) -> Result<()> {
    let path = path(reload_id)?;
    let Some(cards) = crate::rollout_journal::load_json::<Vec<OpenCard>>(&path)? else {
        return Ok(());
    };
    let mut state = state();
    for card in cards {
        let generation = NEXT.fetch_add(1, Ordering::Relaxed);
        let (answer, receiver) = oneshot::channel();
        let request_id = card.request_id;
        state.deferred.insert(
            request_id.clone(),
            Deferred::open(card.requester.clone(), generation, receiver),
        );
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
                kind: AskKind::Question,
                direct: None,
                presented_to: None,
                shown_on: Vec::new(),
                deferred: true,
                answer,
                context_reply: None,
                mcp_scope: None,
                closed: CancellationToken::new(),
                opener: None,
            },
        );
    }
    crate::wake_store::remove(&path)
}
