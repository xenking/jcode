//! Non-published decisions are closed after the ordinary overflow guard.
//! These events never create a handle and never enter replay rank counters.
use super::{Decision, Identity, Pending, Reader, SelectionState, ToolContext, Volumes, label};

pub(in crate::tool) struct Unselected(Decision);

impl Unselected {
    pub(in crate::tool::native_context) fn new(
        reader: &Reader,
        ctx: &ToolContext,
        reason: &'static str,
        raw: Option<&str>,
        pending: Option<&Pending>,
    ) -> Option<Self> {
        let binding = reader.ranking.as_deref()?;
        if !Decision::enabled()
            || binding.scope.0 != ctx.session_id
            || binding.scope.1 != ctx.message_id
            || binding.scope.2 != ctx.tool_call_id
        {
            return None;
        }
        let permitted = raw.filter(|_| binding.current(ctx));
        let mut event = Self::start(ctx, label(binding.requested), reason, permitted);
        if let Some(pending) = pending {
            event.0.elapsed_ms = pending.start.elapsed().as_millis() as u64;
            event.0.queue_ms = pending.measurement.queue_ms;
        }
        Some(event)
    }

    fn start(ctx: &ToolContext, requested: &str, reason: &str, raw: Option<&str>) -> Self {
        Self(Decision {
            schema: "context_selection_v1".into(),
            identity: Identity::for_call(ctx, raw.unwrap_or("unavailable"), "stock"),
            state: if raw.is_some() {
                SelectionState::Passthrough
            } else {
                SelectionState::Unavailable
            },
            phase: "result".into(),
            requested: requested.into(),
            effective: "stock".into(),
            fallback_reason: Some(reason.into()),
            fallback_applied: false,
            volumes: Volumes {
                units: "bytes".into(),
                method: "utf8_guard_output".into(),
                original: raw.map(str::len),
                stock: None,
                shown: 0,
                saved_vs_stock: None,
                hypothetical_savings: None,
            },
            candidates: 0,
            omitted: None,
            incomplete_source: true,
            map_truncated: false,
            available: false,
            queue_ms: 0,
            elapsed_ms: 0,
            ranges: Vec::new(),
        })
    }

    fn finish(mut self, ctx: &ToolContext, shown: &str) -> Decision {
        let d = &mut self.0;
        if d.state == SelectionState::Passthrough {
            d.identity.representation = Identity::for_call(ctx, "", shown).representation;
        }
        d.volumes.stock = Some(shown.len());
        d.volumes.shown = shown.len();
        d.volumes.saved_vs_stock = Some(0);
        self.0
    }

    pub(in crate::tool) fn record(self, ctx: &ToolContext, shown: &str) {
        self.finish(ctx, shown).record();
    }
}
