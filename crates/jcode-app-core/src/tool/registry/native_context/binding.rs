//! Bound to one invocation. Registry clones drop the reader, the goal and any measurements.
use super::{
    CompactionManager, Digest, MAX_DIGEST_TOKENS, Registry, TokenFamily, ToolContext, ToolOutput,
    Value, estimate_text, result_artifact,
    selection::{Method, Pool, Rendered, Span},
};
use crate::{
    config::NativeRanking,
    context_selection::{
        self, CallIntent, Decision, Identity, Measurement, Range, ScoringSettings, SelectionState,
        Volumes,
    },
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

#[path = "outcome.rs"]
mod outcome;
pub(in crate::tool) use outcome::Unselected;

pub(in crate::tool) struct Reader {
    pub(super) family: TokenFamily,
    pub(super) ranking: Option<Box<Binding>>,
}

impl From<TokenFamily> for Reader {
    fn from(family: TokenFamily) -> Self {
        Self {
            family,
            ranking: None,
        }
    }
}

type Authorized = Arc<dyn Fn() -> bool + Send + Sync>;

pub(super) struct Binding {
    scope: (String, String, String),
    current: Authorized,
    requested: NativeRanking,
    goal: CallIntent,
    observation: Option<Mutex<Option<Measurement>>>,
}

impl Registry {
    /// Called by the agent after validating the actual turn, tool profile and model.
    #[doc(hidden)]
    pub fn bind_native_context_selection(
        &mut self,
        manager: &CompactionManager,
        ctx: &ToolContext,
        goal: CallIntent,
        current: Authorized,
        observe: bool,
    ) {
        let requested = manager.effective_config().native_ranking;
        if let Some(reader) = &mut self.native_context_reader {
            reader.ranking = (requested != NativeRanking::Off).then(|| {
                Box::new(Binding {
                    scope: (
                        ctx.session_id.clone(),
                        ctx.message_id.clone(),
                        ctx.tool_call_id.clone(),
                    ),
                    current,
                    requested,
                    goal,
                    observation: observe.then(|| Mutex::new(None)),
                })
            });
        }
    }

    /// Instrumented, local replay only. This consumes the last completed decision.
    #[doc(hidden)]
    pub fn take_last_selection(&self) -> Option<Measurement> {
        let binding = self.native_context_reader.as_ref()?.ranking.as_ref()?;
        match binding.observation.as_ref()?.lock() {
            Ok(mut slot) => slot.take(),
            Err(_) => None,
        }
    }
}

fn label(mode: NativeRanking) -> &'static str {
    match mode {
        NativeRanking::Off => "digest",
        NativeRanking::Lexical => "lexical",
        NativeRanking::Neural => "neural",
        NativeRanking::Hybrid => "hybrid",
    }
}

pub(super) struct Pending {
    start: Instant,
    effective: NativeRanking,
    reason: Option<&'static str>,
    measurement: context_selection::Work,
    spans: Vec<Span>,
    candidates: usize,
    incomplete: bool,
}

struct Cancel(Arc<AtomicBool>);
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl Binding {
    pub(super) fn current(&self, ctx: &ToolContext) -> bool {
        self.scope.0 == ctx.session_id
            && self.scope.1 == ctx.message_id
            && self.scope.2 == ctx.tool_call_id
            && !ctx
                .graceful_shutdown_signal
                .as_ref()
                .is_some_and(|signal| signal.is_set())
            && (self.current)()
    }

    async fn neural(
        &self,
        items: Vec<&str>,
        queue: Arc<context_selection::QueueTime>,
    ) -> Result<context_selection::Scores, &'static str> {
        if !(self.current)() {
            return Err("cancelled");
        }
        let work: Vec<_> = items.into_iter().map(str::to_owned).collect();
        let goal = self.goal.clone();
        let current = self.current.clone();
        let settings = ScoringSettings::from_environment();
        let timeout = settings.timeout();
        let cancelled = Cancel(Arc::new(AtomicBool::new(false)));
        let flag = Arc::clone(&cancelled.0);
        let scored = tokio::task::spawn_blocking(move || {
            let slices: Vec<_> = work.iter().map(String::as_str).collect();
            context_selection::score(
                &settings,
                "",
                &slices,
                goal.text(),
                &|| flag.load(Ordering::Acquire) || !current(),
                &queue,
            )
        });
        // The outer wait includes blocking-pool admission. The Bash owner's
        // signal covers its actual remaining foreground time and manual
        // handoff. Dropping Cancel also stops an already submitted job.
        wait_for_ranking(timeout, async { scored.await.map_err(|_| "scorer_join")? }).await
    }

    pub(super) async fn select(
        &self,
        name: &str,
        input: &Value,
        output: &ToolOutput,
        digest: &mut Digest,
        family: TokenFamily,
        max_bytes: usize,
    ) -> Pending {
        let mut pending = Pending {
            start: Instant::now(),
            effective: NativeRanking::Off,
            reason: Some("unsupported_shape"),
            measurement: context_selection::Work::default(),
            spans: Vec::new(),
            candidates: 0,
            incomplete: true,
        };
        let Some(pool) = Pool::extract(name, input, output, &digest.body, self.goal.text()) else {
            return pending;
        };
        let items = pool.items();
        pending.measurement.items = items.len();
        pending.candidates = items.len();
        if self.goal.text().is_empty() {
            pending.reason = Some("empty_intent");
            return pending;
        }
        let mut mode = self.requested;
        pending.reason = None;
        let mut scores = None;
        if matches!(mode, NativeRanking::Neural | NativeRanking::Hybrid) {
            let begin = Instant::now();
            let queue = Arc::new(context_selection::QueueTime::default());
            let result = self.neural(items, Arc::clone(&queue)).await;
            pending.measurement.queue_ms = queue.millis();
            pending.measurement.scoring_ns = nanos(begin);
            match result {
                Ok(s) => {
                    pending.measurement.record(&s);
                    scores = Some(s.scores);
                }
                Err(reason) => {
                    mode = NativeRanking::Lexical;
                    pending.reason = Some(reason);
                }
            }
        }
        let method = match mode {
            NativeRanking::Neural => Method::Neural,
            NativeRanking::Hybrid => Method::Hybrid,
            NativeRanking::Lexical | NativeRanking::Off => Method::Lexical,
        };
        let source = &output.output;
        let receipt = Digest {
            body: String::new(),
        }
        .render(source.len(), result_artifact::SAMPLE_HANDLE);
        let budget = MAX_DIGEST_TOKENS.saturating_sub(estimate_text(family, &receipt));
        let render = Instant::now();
        if let Some(Rendered {
            body,
            spans,
            incomplete,
            candidates,
        }) = pool.render(method, scores.as_deref(), family, budget)
        {
            let selected = Digest { body };
            if selected.fits(source, estimate_text(family, source), family, max_bytes) {
                *digest = selected;
                pending.effective = mode;
                pending.spans = spans;
                pending.incomplete = incomplete;
                pending.candidates = candidates;
            }
        }
        pending.measurement.render_ns = nanos(render);
        if pending.effective == NativeRanking::Off {
            pending.reason = Some(pending.reason.unwrap_or("display_budget"));
        }
        pending
    }

    pub(super) fn publish(
        &self,
        ctx: &ToolContext,
        pending: Pending,
        raw: &str,
        shown: &str,
        limit: usize,
    ) {
        if self.observation.is_none() && !Decision::enabled() {
            return;
        }
        let stock = result_artifact::stock_preview_bytes(raw, limit);
        let ranges = correspondence(raw, pending.spans);
        let omitted = (!ranges.is_empty()).then(|| {
            ranges
                .iter()
                .filter(|r| r.shown_lines.is_none())
                .map(|r| r.original_lines[1] + 1 - r.original_lines[0])
                .sum()
        });
        let fallback = pending.reason.is_some();
        let decision = Decision {
            schema: "context_selection_v1".into(),
            identity: Identity::for_call(ctx, raw, shown),
            state: if fallback {
                SelectionState::Fallback
            } else {
                SelectionState::Applied
            },
            phase: "result".into(),
            requested: label(self.requested).into(),
            effective: label(pending.effective).into(),
            fallback_reason: pending.reason.map(String::from),
            // Publication requires a verified, installed reduction. Off here
            // means a P0 digest. The unmodified guard records stock separately.
            fallback_applied: fallback,
            volumes: Volumes {
                units: "bytes".into(),
                method: "utf8".into(),
                original: Some(raw.len()),
                stock: Some(stock),
                shown: shown.len(),
                saved_vs_stock: Some(stock as i64 - shown.len() as i64),
                hypothetical_savings: None,
            },
            candidates: pending.candidates,
            omitted,
            incomplete_source: pending.incomplete,
            map_truncated: ranges.is_empty()
                || ranges
                    .last()
                    .is_none_or(|r| r.original_lines[1] != raw.lines().count()),
            available: true,
            queue_ms: pending.measurement.queue_ms,
            elapsed_ms: pending.start.elapsed().as_millis() as u64,
            ranges,
        };
        if let Some(observation) = &self.observation
            && let Ok(mut slot) = observation.lock()
        {
            *slot = Some(Measurement {
                decision: decision.clone(),
                work: pending.measurement,
            });
        }
        decision.record();
    }
}

async fn wait_for_ranking<T>(
    timeout: std::time::Duration,
    future: impl std::future::Future<Output = Result<T, &'static str>>,
) -> Result<T, &'static str> {
    let handoff = crate::tool::BASH_HANDOFF
        .try_with(|bash| bash.request.clone())
        .ok();
    let requested = async {
        match handoff {
            Some(signal) => signal.notified().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        _ = requested => Err("bash_handoff"),
        answer = tokio::time::timeout(timeout, future) => answer.unwrap_or(Err("timeout")),
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn native_context_ranking_yields_to_bash_handoff() {
    let bash = crate::tool::BashHandoff::for_tool("bash").unwrap();
    let signal = bash.request.clone();
    let result = crate::tool::BASH_HANDOFF
        .scope(bash, async {
            wait_for_ranking::<()>(std::time::Duration::from_secs(1), async {
                signal.fire();
                std::future::pending().await
            })
            .await
        })
        .await;
    assert_eq!(result, Err("bash_handoff"));
}

fn nanos(start: Instant) -> u64 {
    start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
}

fn correspondence(raw: &str, spans: Vec<Span>) -> Vec<Range> {
    // The first displayed line is the synthetic receipt. Line numbers refer to the unstripped original.
    let mut lines = raw.lines().enumerate().peekable();
    let mut ranges = Vec::with_capacity(spans.len());
    for span in spans {
        let mut bounds = None;
        while let Some(&(index, line)) = lines.peek() {
            if index >= span.last {
                break;
            }
            if index + 1 >= span.first {
                let start = line.as_ptr() as usize - raw.as_ptr() as usize;
                let b = bounds.get_or_insert([start, start]);
                b[1] = start + line.len();
            }
            lines.next();
        }
        ranges.push(Range {
            original_lines: [span.first, span.last],
            file_line: span.file_line,
            source_bytes: bounds.filter(|[a, b]| a < b),
            shown_lines: span.shown.map(|(a, b)| [a + 1, b + 1]),
            reason: span.reason.to_owned(),
            rank: span.rank,
        });
    }
    ranges
}
