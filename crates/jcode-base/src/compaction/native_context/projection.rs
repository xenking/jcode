use std::collections::HashMap;
use std::sync::Mutex;

use super::{
    CompactionManager, FoldBlock, FoldLedger, FoldRoute, FoldState, History, MAX_BLOCKS,
    RECEIPT_LOOKBACK, Range, Session, content_token_estimate, evidence_refs, input_at, overlaps,
    receipt_at,
};

use crate::compaction::{CompactionProjection, CompactionReplayFormat, Message};

#[derive(Default)]
pub(in crate::compaction) struct NativeContextRuntime {
    pub(super) history: Mutex<History>,
    projection: Vec<Range<usize>>,
    owner: Option<ProjectionOwner>,
    refreshed: bool,
}

#[derive(PartialEq, Eq)]
struct ProjectionOwner {
    session_id: String,
    migration_epoch: u64,
    revision: u64,
    route: FoldRoute,
}

impl ProjectionOwner {
    fn matches(&self, session: &Session, route: &FoldRoute) -> bool {
        self.session_id == session.id()
            && self.migration_epoch == session.migration_epoch()
            && self.revision == session.native_context_revision()
            && &self.route == route
    }
}

impl CompactionManager {
    pub fn has_native_context_projection(&self) -> bool {
        !self.native_context.projection.is_empty()
            && self
                .native_context
                .projection
                .iter()
                .any(|range| range.start >= self.compacted_count)
    }

    /// Whether this block is actually authorized and effective in the current view.
    pub fn native_context_block_effective(&self, session: &Session, block: &FoldBlock) -> bool {
        if block.range.start < self.compacted_count
            || !self.native_context.projection.contains(&block.range)
            || !self
                .native_context
                .owner
                .as_ref()
                .is_some_and(|owner| owner.matches(session, &self.active_route))
        {
            return false;
        }
        let mut hist = self.native_history();
        hist.update(session);
        hist.boundary(session.message_count())
            && hist.safe_suffix(block.range.start)
            && self.block_canon_valid(session, &hist, block)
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
        let owner = ProjectionOwner {
            session_id: session.id().to_owned(),
            migration_epoch: session.migration_epoch(),
            revision: session.native_context_revision(),
            route: self.active_route.clone(),
        };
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
            next.blocks
                .retain(|block| self.block_canon_valid(session, &hist, block));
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
                let Ok((expected, handles)) =
                    self.candidate_receipt(session, &hist, &range, &input, &mut verified)
                else {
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
                    || block.result_handles.iter().any(|handle| !verified(handle))
                {
                    block.defer();
                    continue;
                }
                if cold && !self.is_compacting() {
                    block.state = FoldState::Applied {
                        route: self.active_route.clone(),
                    };
                }
                if matches!(&block.state, FoldState::Applied { route } if route == &self.active_route)
                    && (cold
                        || resuming
                        || (old_owner.as_ref() == Some(&owner)
                            && old_projection.contains(&block.range)))
                {
                    projection.push(block.range.clone());
                } else {
                    block.defer();
                }
            }
        }
        if previous.map_or(!next.blocks.is_empty(), |ledger| {
            ledger.blocks != next.blocks
        }) {
            session.publish_native_context(next)?;
        }
        projection.sort_unstable_by_key(|range| range.start);
        let changed = old_projection != projection
            || (!projection.is_empty() && old_owner.as_ref() != Some(&owner));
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
        if format.accepts_native_summary()
            || !self.has_native_context_projection()
            || !self
                .native_context
                .owner
                .as_ref()
                .is_some_and(|owner| owner.matches(session, &self.active_route))
        {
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
        let mut hist = self.native_history();
        hist.update(session);
        if !hist.boundary(session.message_count()) {
            return;
        }
        let Some(ledger) = session
            .native_context_ledger()
            .filter(|ledger| ledger.owns(session))
        else {
            return;
        };
        let Some(prefix_len) = projection
            .messages
            .len()
            .checked_sub(session.message_count().saturating_sub(self.compacted_count))
        else {
            return;
        };
        for range in self.native_context.projection.iter().rev() {
            if range.start < self.compacted_count
                || !hist.safe_suffix(range.start)
                || !ledger.blocks.iter().any(|block| {
                    block.applied()
                        && &block.range == range
                        && self.block_canon_valid(session, &hist, block)
                })
            {
                continue;
            }
            let start = prefix_len + range.start - self.compacted_count;
            let end = start + range.len();
            projection.messages.drain(start..end);
        }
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
