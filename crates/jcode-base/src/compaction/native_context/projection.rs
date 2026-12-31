use std::collections::HashMap;
use std::sync::Mutex;

use super::{
    CompactionManager, FoldBlock, FoldLedger, FoldRoute, FoldState, History, MAX_BLOCKS,
    RECEIPT_LOOKBACK, Range, Session, content_token_estimate, evidence_refs, input_at, overlaps,
    range_tokens, receipt_at, verified_handles,
};

use crate::compaction::{CompactionProjection, CompactionReplayFormat, Message};

#[derive(Default)]
pub(in crate::compaction) struct NativeContextRuntime {
    pub(super) history: Mutex<History>,
    pub(super) projection: Vec<ProjectedFold>,
    pub(super) cold_resume: Option<super::cold_resume::ColdProjection>,
    owner: Option<ProjectionOwner>,
    refreshed: bool,
}

#[derive(PartialEq, Eq)]
pub(super) struct ProjectedFold {
    pub(super) id: String,
    range: Range<usize>,
    pub(super) source_tokens: usize,
    handles: Vec<String>,
}

struct ProjectionOwner {
    session_id: String,
    migration_epoch: u64,
    route: FoldRoute,
    verified_len: usize,
    verified_prefix: Option<[u8; 32]>,
}

impl ProjectionOwner {
    fn matches_scope(&self, session: &Session, route: &FoldRoute) -> bool {
        self.session_id == session.id()
            && self.migration_epoch == session.migration_epoch()
            && &self.route == route
    }

    fn matches_verified_prefix(&self, history: &History) -> bool {
        history.prefix(self.verified_len) == self.verified_prefix.as_ref()
    }
}

impl CompactionManager {
    pub fn has_native_context_projection(&self) -> bool {
        !self.native_context.projection.is_empty()
            && self
                .native_context
                .projection
                .iter()
                .any(|fold| fold.range.start >= self.compacted_count)
    }

    /// Whether this block is actually authorized and effective in the current view.
    pub fn native_context_block_effective(&self, session: &Session, block: &FoldBlock) -> bool {
        block.applied()
            && self
                .effective_native_folds(session)
                .iter()
                .any(|fold| fold.id == block.id && fold.range == block.range)
    }

    /// Report the last authorized replay while the current tool group is still open.
    pub fn native_context_block_in_last_request(
        &self,
        session: &Session,
        block: &FoldBlock,
    ) -> bool {
        block.applied()
            && block.range.start >= self.compacted_count
            && self
                .native_context
                .projection
                .iter()
                .any(|fold| fold.id == block.id && fold.range == block.range)
            && self
                .authorized_native_history(session)
                .is_some_and(|hist| self.block_canon_valid(session, &hist, block))
    }

    fn authorized_native_history(
        &self,
        session: &Session,
    ) -> Option<std::sync::MutexGuard<'_, History>> {
        if !session.can_publish_native_context() || !self.has_native_context_projection() {
            return None;
        }
        let owner = self
            .native_context
            .owner
            .as_ref()
            .filter(|owner| owner.matches_scope(session, &self.active_route))?;
        let mut hist = self.native_history();
        hist.update(session);
        owner.matches_verified_prefix(&hist).then_some(hist)
    }

    pub(super) fn effective_native_folds<'a>(
        &'a self,
        session: &Session,
    ) -> Vec<&'a ProjectedFold> {
        let Some(hist) = self.authorized_native_history(session) else {
            return Vec::new();
        };
        let Some(ledger) = session
            .native_context_ledger()
            .filter(|ledger| ledger.owns(session))
        else {
            return Vec::new();
        };
        if !hist.boundary(session.message_count()) {
            return Vec::new();
        }
        self.native_context
            .projection
            .iter()
            .filter(|fold| {
                fold.range.start >= self.compacted_count
                    && hist.safe_suffix(fold.range.start)
                    && ledger.blocks.iter().any(|block| {
                        block.applied()
                            && block.id == fold.id
                            && block.range == fold.range
                            && self.block_canon_valid(session, &hist, block)
                    })
            })
            .collect()
    }

    /// Revalidate canonical receipts and publish folds with the current owner's authorization.
    pub fn refresh_native_context(
        &mut self,
        session: &mut Session,
        allowed: bool,
        cold: bool,
        mut available: impl FnMut(&str) -> bool,
    ) -> anyhow::Result<bool> {
        let old_projection = std::mem::take(&mut self.native_context.projection);
        let old_owner = self.native_context.owner.take();
        let resuming = !std::mem::replace(&mut self.native_context.refreshed, true);
        if !allowed || !session.can_publish_native_context() {
            session.defer_native_context();
            return Ok(!old_projection.is_empty());
        }
        let end = session.message_count();
        let recent = end.saturating_sub(RECEIPT_LOOKBACK)..end.saturating_sub(1);
        let receipts: Vec<_> = recent
            .filter_map(|carrier| {
                let (tool_id, input) = input_at(session, carrier)?;
                let receipt = receipt_at(session, carrier, tool_id)?;
                Some((carrier, tool_id, input, receipt))
            })
            .collect();
        if receipts.is_empty() && !session.has_native_context_blocks() {
            return Ok(!old_projection.is_empty());
        }
        if session.migration_lease_block().is_some() {
            return Ok(!old_projection.is_empty());
        }
        let previous = session
            .native_context_ledger()
            .filter(|ledger| ledger.owns(session));
        let mut next = previous
            .cloned()
            .unwrap_or_else(|| FoldLedger::for_session(session));
        let mut projection = Vec::new();
        let owner;
        let previously_verified;
        let mut artifacts = HashMap::new();
        let mut verified = |handle: &str| {
            *artifacts
                .entry(handle.to_owned())
                .or_insert_with(|| available(handle))
        };
        {
            let mut hist = self.native_history();
            hist.update(session);
            if hist.events.len() != end || !hist.boundary(end) {
                return Ok(!old_projection.is_empty());
            }
            owner = ProjectionOwner {
                session_id: session.id().to_owned(),
                migration_epoch: session.migration_epoch(),
                route: self.active_route.clone(),
                verified_len: end,
                verified_prefix: hist.prefix(end).copied(),
            };
            previously_verified = old_owner.as_ref().is_some_and(|previous| {
                previous.matches_scope(session, &self.active_route)
                    && previous.matches_verified_prefix(&hist)
            });
            next.blocks.sort_unstable_by_key(|block| block.range.start);
            let mut covered_until = 0;
            next.blocks.retain(|block| {
                if block.range.start < covered_until
                    || !self.block_canon_valid(session, &hist, block)
                {
                    return false;
                }
                covered_until = block.range.end;
                true
            });
            for (carrier, tool_id, input, recorded) in receipts {
                if next.blocks.len() >= MAX_BLOCKS || self.is_compacting() {
                    break;
                }
                if next.blocks.iter().any(|block| block.id == recorded.id)
                    || !hist.boundary(carrier)
                    || !hist.boundary(carrier + 2)
                    || !hist.unique_pair(tool_id)
                {
                    continue;
                }
                let Ok(range) = self.candidate_range(session, &hist, &input) else {
                    continue;
                };
                if range.end > carrier
                    || next
                        .blocks
                        .iter()
                        .any(|block| overlaps(&block.range, &range))
                {
                    continue;
                }
                let Ok((expected, handles)) = self.candidate_receipt(
                    session,
                    &hist,
                    &range,
                    &input,
                    Some(carrier),
                    &mut verified,
                ) else {
                    continue;
                };
                if recorded != expected {
                    continue;
                }
                let Some(prefix) = hist.prefix(carrier + 2).copied() else {
                    continue;
                };
                next.blocks.push(FoldBlock {
                    id: recorded.id,
                    topic: input.topic.to_owned(),
                    sources: evidence_refs(&hist, &range),
                    evidence: input.evidence,
                    range,
                    carrier,
                    acknowledged_prefix: prefix,
                    result_handles: handles,
                    state: FoldState::Deferred,
                    before_tokens: recorded.before_tokens,
                    after_tokens: recorded.after_tokens,
                });
            }
            for block in &mut next.blocks {
                if !self.block_canon_valid(session, &hist, block)
                    || block.range.start < self.compacted_count
                    || !hist.safe_suffix(block.range.start)
                {
                    block.defer();
                    continue;
                }
                if cold && !self.is_compacting() {
                    block.state = FoldState::Applied {
                        route: self.active_route.clone(),
                    };
                }
                let previous = previously_verified
                    .then(|| {
                        old_projection
                            .iter()
                            .find(|fold| fold.id == block.id && fold.range == block.range)
                    })
                    .flatten();
                if matches!(&block.state, FoldState::Applied { route } if route == &self.active_route)
                    && (cold || resuming || previous.is_some())
                {
                    // The persisted handle list is derived. Recover it from
                    // the canonical events before accepting a resumed block.
                    let available = if let Some(known) = previous {
                        known.handles == block.result_handles
                            && known.handles.iter().all(|handle| verified(handle))
                    } else {
                        verified_handles(session, &hist, &block.range, &mut verified)
                            .is_ok_and(|handles| handles == block.result_handles)
                    };
                    if !available {
                        block.defer();
                        continue;
                    }
                    let source_tokens = previous.map_or_else(
                        || range_tokens(session, self.family, &block.range),
                        |fold| fold.source_tokens,
                    );
                    projection.push(ProjectedFold {
                        id: block.id.clone(),
                        range: block.range.clone(),
                        source_tokens,
                        handles: block.result_handles.clone(),
                    });
                } else {
                    block.defer();
                }
            }
        }
        next.blocks.sort_unstable_by_key(|block| block.range.start);
        if previous.map_or(!next.blocks.is_empty(), |ledger| {
            ledger.blocks != next.blocks
        }) {
            session.publish_native_context(next)?;
        }
        projection.sort_unstable_by_key(|fold| fold.range.start);
        let changed =
            old_projection != projection || (!projection.is_empty() && !previously_verified);
        self.native_context.owner = Some(owner);
        self.native_context.projection = projection;
        Ok(changed)
    }

    pub(in crate::compaction) fn project_native_context(
        &self,
        session: &Session,
        external: Option<&[Message]>,
        format: CompactionReplayFormat,
        projection: &mut CompactionProjection,
    ) {
        if format.accepts_native_summary() {
            return;
        }
        let effective = self.effective_native_folds(session);
        if effective.is_empty() {
            return;
        }
        if let Some(external) = external
            && (external.len() != session.message_count()
                || external
                    .iter()
                    .zip(session.iter_messages_from(0))
                    .any(|(view, row)| {
                        let canonical = row.to_provider_message();
                        view.role != canonical.role
                            || view.timestamp != canonical.timestamp
                            || (!view.content.shares_storage_with(&canonical.content)
                                && view.content.as_slice() != canonical.content.as_slice())
                    }))
        {
            return;
        }
        let Some(prefix_len) = projection
            .messages
            .len()
            .checked_sub(session.message_count().saturating_sub(self.compacted_count))
        else {
            return;
        };
        let control = crate::compaction::native_proof::before(&projection.messages);
        self.project_cold_resume(session, prefix_len, &effective, projection);
        for fold in effective.into_iter().rev() {
            let start = prefix_len + fold.range.start - self.compacted_count;
            let end = start + fold.range.len();
            projection.messages.drain(start..end);
        }
        if let Some(control) = control {
            control.bind(&projection.messages);
        }
    }

    /// Estimate the current session's replay using the canonical rolling estimate
    /// and the authorized fold spans. Include normal system and tool overhead.
    pub fn token_estimate_for_session(
        &self,
        session: &mut Session,
        format: CompactionReplayFormat,
    ) -> usize {
        let omitted = if format.accepts_native_summary() {
            0
        } else {
            self.effective_native_folds(session)
                .into_iter()
                .map(|fold| fold.source_tokens)
                .sum()
        };
        self.token_estimate_with(session.provider_messages())
            .saturating_sub(omitted)
            .saturating_add(self.cold_resume_tokens(session, format))
    }

    /// Status runs in an open tool group. Start from the live transcript and
    /// subtract just the source rows hidden in the last authorized request.
    pub fn native_context_usage(&self, session: &Session, omitted: usize) -> (usize, usize) {
        let active = range_tokens(
            session,
            self.family,
            &(self.compacted_count.min(session.message_count())..session.message_count()),
        );
        let overlay = if omitted == 0 {
            0
        } else {
            self.last_request_cold_tokens(session)
        };
        let history = active.saturating_sub(omitted).saturating_add(overlay);
        (
            history,
            self.anchored_token_count(self.token_estimate().saturating_add(history)),
        )
    }

    /// Conservative occupancy for an authorized replay. A stock reduction can
    /// change eligibility, so callers must refresh the projection after a wait.
    pub fn native_context_occupancy(
        &self,
        session: &mut Session,
        format: CompactionReplayFormat,
    ) -> Option<usize> {
        if self.is_compacting() {
            return None;
        }
        self.projected_occupancy(session, format)
    }

    fn projected_occupancy(
        &self,
        session: &mut Session,
        format: CompactionReplayFormat,
    ) -> Option<usize> {
        if format.accepts_native_summary() || !self.has_native_context_projection() {
            return None;
        }
        let estimate = self.token_estimate_for_session(session, format);
        (estimate < self.token_estimate_with(session.provider_messages()))
            .then(|| self.anchored_token_count(estimate).max(estimate))
    }

    /// A verified replay may need a background summary but still have ample
    /// room for this request. Measure the currently authorized projection
    /// again after a refresh, even with a pending background summary.
    pub fn native_context_below_critical(
        &self,
        session: &mut Session,
        format: CompactionReplayFormat,
    ) -> bool {
        let hard = self.model_token_budget.max(self.token_budget).max(1);
        self.projected_occupancy(session, format)
            .is_some_and(|occupied| {
                (occupied as f32 / hard as f32) < crate::compaction::CRITICAL_THRESHOLD
            })
    }

    /// Never compete with a verified reduction below the request targets.
    /// Proactive and semantic triggers still run independently on warm turns.
    pub fn native_context_fits(
        &self,
        session: &mut Session,
        format: CompactionReplayFormat,
        now: std::time::SystemTime,
        ttl: Option<u64>,
    ) -> bool {
        let Some(occupied) = self.native_context_occupancy(session, format) else {
            return false;
        };
        let hard = self.model_token_budget.max(self.token_budget).max(1);
        self.resolved_compaction_threshold_tokens()
            .is_some_and(|limit| occupied < limit)
            && (occupied as f32 / hard as f32) < crate::compaction::CRITICAL_THRESHOLD
            && self
                .cache_expiry_request_target(session.provider_messages(), now, ttl)
                .is_none_or(|target| occupied < target)
    }

    /// Estimate the actual replay after tool folds, stock checkpoints and plan projection.
    pub fn native_context_projected_tokens(&self, projection: &CompactionProjection) -> usize {
        projection
            .messages
            .iter()
            .map(|message| content_token_estimate(self.family, &message.content))
            .sum()
    }
}
