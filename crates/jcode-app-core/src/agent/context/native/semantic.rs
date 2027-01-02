//! Bounded, on-demand retrieval over a call's authorized historical prefix.
use super::{BoundCall, CompactionManager, Session, ToolContext, ToolOutput, navigation};
use crate::context_selection::{self, SearchStats};
use crate::message::{ContentBlock, Role, redact_preview_secrets};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::ops::Range;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

const VERSION: &str = "semantic-v1";
const MAX_ROWS: usize = 512;
const ROWS_PER_EPISODE: usize = 16;
const MAX_PARTS_PER_ROW: usize = 8;
const MAX_SOURCES: usize = 48;
const MAX_SUMMARIES: usize = 8;
const MAX_WINDOWS: usize = 96;
const WINDOW_BYTES: usize = 256;
const RANKING_CONTEXT: &str = "Retrieve relevant historical passages from a coding session.";

pub(super) fn requested(input: &Value) -> bool {
    input["action"] == "search" && input["mode"] == "semantic"
}

struct Request {
    query: String,
    cursor: Option<Cursor>,
    limit: usize,
}

impl Request {
    fn parse(input: &Value) -> Result<Self> {
        #[derive(serde::Deserialize)]
        struct Arguments {
            query: String,
            cursor: Option<String>,
            limit: Option<usize>,
        }
        let Arguments {
            query,
            cursor,
            limit,
        } = serde_json::from_value(input.clone()).context("invalid semantic search arguments")?;
        ensure!(
            !query.trim().is_empty() && query.len() <= 256,
            "query must be 1..256 UTF-8 bytes"
        );
        ensure!(
            redact_preview_secrets(&query) == query,
            "remove private credentials from the search query"
        );
        Ok(Self {
            query,
            cursor: cursor.as_deref().map(Cursor::parse).transpose()?,
            limit: limit.unwrap_or(5).clamp(1, 8),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ranking {
    Neural,
    ExactFallback,
    ExactOnly,
}

impl Ranking {
    fn name(self) -> &'static str {
        match self {
            Self::Neural => "semantic",
            Self::ExactFallback => "exact_fallback",
            Self::ExactOnly => "exact",
        }
    }
}

struct RankedPassages {
    scores: Vec<f32>,
    queue_ms: u64,
    question_trimmed: bool,
}

enum RankedSearch {
    Neural(RankedPassages),
    Exact(Option<&'static str>),
}

impl RankedSearch {
    fn mode(&self) -> Ranking {
        match self {
            Self::Neural(_) => Ranking::Neural,
            Self::Exact(Some(_)) => Ranking::ExactFallback,
            Self::Exact(None) => Ranking::ExactOnly,
        }
    }

    fn fallback(&self) -> Option<&'static str> {
        match self {
            Self::Exact(reason) => *reason,
            Self::Neural(_) => None,
        }
    }

    fn scored(&self) -> Option<&RankedPassages> {
        match self {
            Self::Neural(scored) => Some(scored),
            Self::Exact(_) => None,
        }
    }
}

struct Cursor {
    cutoff: usize,
    offset: usize,
    ranking: Ranking,
    revision: String,
}

impl Cursor {
    fn parse(input: &str) -> Result<Self> {
        let invalid = "invalid semantic cursor; restart search without a cursor";
        let mut fields = input.split(':');
        ensure!(
            input.len() <= 160 && fields.next() == Some(VERSION),
            "{invalid}"
        );
        let number =
            |field: Option<&str>| field.context(invalid)?.parse::<usize>().context(invalid);
        let cutoff = number(fields.next())?;
        let offset = number(fields.next())?;
        ensure!(
            (1..MAX_SOURCES + MAX_SUMMARIES).contains(&offset),
            "{invalid}"
        );
        let ranking = match fields.next() {
            Some("semantic") => Ranking::Neural,
            Some("exact_fallback") => Ranking::ExactFallback,
            Some("exact") => Ranking::ExactOnly,
            _ => anyhow::bail!("{invalid}"),
        };
        let revision = fields
            .next()
            .filter(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .context(invalid)?;
        ensure!(fields.next().is_none(), "{invalid}");
        Ok(Self {
            cutoff,
            offset,
            ranking,
            revision: revision.to_owned(),
        })
    }

    fn encode(cutoff: usize, offset: usize, ranking: Ranking, revision: &str) -> String {
        format!("{VERSION}:{cutoff}:{offset}:{}:{revision}", ranking.name())
    }
}

#[derive(PartialEq, Eq)]
struct Summary {
    id: String,
    text: String,
}

fn fold_summaries(
    session: &Session,
    manager: &CompactionManager,
    cutoff: usize,
) -> (Vec<Summary>, bool) {
    if !session.has_native_context_blocks() {
        return (Vec::new(), false);
    }
    let summaries: Vec<_> = manager
        .native_context_blocks(session)
        .into_iter()
        .filter_map(|block| {
            let text = block.summary_before(session, cutoff)?;
            Some(Summary {
                id: format!("{}#summary", block.id),
                text: text.to_owned(),
            })
        })
        .collect();
    let bounded = summaries.len() > MAX_SUMMARIES;
    let picked = spread(summaries.len(), MAX_SUMMARIES).collect::<HashSet<_>>();
    (
        summaries
            .into_iter()
            .enumerate()
            .filter_map(|(idx, s)| picked.contains(&idx).then_some(s))
            .collect(),
        bounded,
    )
}

struct Source {
    id: String,
    kind: &'static str,
    bytes: usize,
    redacted: bool,
    error: bool,
    artifact: Option<(String, usize)>,
}

struct Passage {
    source: usize,
    span: Range<usize>,
    lines: [usize; 2],
    text: String,
    exact: bool,
}

impl Passage {
    fn new(source: usize, text: &str, span: Range<usize>, exact: bool) -> Self {
        let excerpt = &text[span.clone()];
        let first = 1 + text[..span.start]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count();
        let last = first
            + excerpt
                .strip_suffix('\n')
                .unwrap_or(excerpt)
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count();
        Self {
            source,
            span,
            lines: [first, last],
            text: excerpt.to_owned(),
            exact,
        }
    }
}

struct Corpus {
    cutoff: usize,
    scope_revision: String,
    sources: Vec<Source>,
    exact: Vec<Passage>,
    windows: Vec<Passage>,
    unavailable: usize,
    bounded: bool,
}

fn call_cutoff(session: &Session, ctx: &ToolContext) -> Result<usize> {
    session.iter_messages().enumerate().rev().take(MAX_ROWS).find_map(|(index, row)| {
        (row.id == ctx.message_id && row.role == Role::Assistant && row.content.iter().any(|block| {
            matches!(block, ContentBlock::ToolUse { id, name, .. } if id == &ctx.tool_call_id && name.strip_prefix("functions.").unwrap_or(name) == super::NAME)
        })).then_some(index)
    }).context("semantic search cannot verify the tool call's history boundary")
}

fn spread(len: usize, cap: usize) -> impl Iterator<Item = usize> {
    let count = len.min(cap);
    (0..count).map(move |i| {
        if count == 1 {
            len / 2
        } else {
            i * (len - 1) / (count - 1)
        }
    })
}

fn episode_rows(len: usize) -> impl Iterator<Item = usize> {
    let width = ROWS_PER_EPISODE.min(len);
    let (episodes, full) = if len <= MAX_ROWS {
        (0, len)
    } else {
        (MAX_ROWS / ROWS_PER_EPISODE, 0)
    };
    (0..full).chain(
        spread(len.saturating_sub(width) + 1, episodes).flat_map(move |start| start..start + width),
    )
}

fn hash(value: &impl serde::Serialize) -> Result<String> {
    let bytes = serde_json::to_vec(value).context("cannot encode semantic search identity")?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

enum SourceRead {
    Ready(Source, String),
    Limited,
    Unavailable,
}

fn source(
    session: &Session,
    index: usize,
    part: usize,
    block: &ContentBlock,
    bytes: &mut usize,
    authorize: &impl Fn() -> Result<()>,
) -> Result<SourceRead> {
    let (raw, kind, error, artifact) = match block {
        ContentBlock::Text { text, .. } | ContentBlock::ToolResult { content: text, .. }
            if text.len() > navigation::MAX_ARTIFACT =>
        {
            return Ok(SourceRead::Limited);
        }
        ContentBlock::Text { text, .. } => (
            std::borrow::Cow::Borrowed(text.as_str()),
            "message",
            false,
            None,
        ),
        ContentBlock::ToolResult {
            content, is_error, ..
        } => {
            if let Some(handle) = navigation::result_handle(content) {
                authorize()?;
                let Ok(size) = crate::session::open_result_artifact(session.id(), handle)
                    .and_then(|file| Ok(file.metadata()?.len()))
                    .and_then(|size| Ok(usize::try_from(size)?))
                else {
                    return Ok(SourceRead::Unavailable);
                };
                if size > (*bytes).min(navigation::MAX_ARTIFACT) {
                    return Ok(SourceRead::Limited);
                }
                *bytes -= size;
                let Ok(raw) = crate::session::verified_context_original(session.id(), handle, size)
                else {
                    return Ok(SourceRead::Unavailable);
                };
                (
                    std::borrow::Cow::Owned(raw),
                    "artifact",
                    is_error.unwrap_or(false),
                    Some((handle.to_owned(), size)),
                )
            } else {
                if content.contains("[Tool output truncated by jcode:") {
                    return Ok(SourceRead::Unavailable);
                }
                (
                    std::borrow::Cow::Borrowed(content.as_str()),
                    "tool_result",
                    is_error.unwrap_or(false),
                    None,
                )
            }
        }
        _ => anyhow::bail!("ineligible semantic search source"),
    };
    if artifact.is_none() {
        if raw.len() > *bytes {
            return Ok(SourceRead::Limited);
        }
        *bytes -= raw.len();
    }
    let text = redact_preview_secrets(&raw);
    let id = navigation::passage_id(session, index, part, block)
        .context("source revision unavailable")?;
    Ok(SourceRead::Ready(
        Source {
            id,
            kind,
            bytes: text.len(),
            redacted: text != raw,
            error,
            artifact,
        },
        text,
    ))
}

impl Corpus {
    fn collect(
        session: &Session,
        cutoff: usize,
        summaries: &[Summary],
        summaries_bounded: bool,
        query: &str,
        authorize: impl Fn() -> Result<()>,
    ) -> Result<Self> {
        authorize()?;
        let mut bounded = summaries_bounded || cutoff > MAX_ROWS;
        let mut descriptors = Vec::new();
        for index in episode_rows(cutoff) {
            let row = session
                .message_at(index)
                .context("search boundary is stale")?;
            if !navigation::visible(session, row)
                || !matches!(row.role, Role::Assistant | Role::User)
            {
                continue;
            }
            bounded |= row.content.len() > MAX_PARTS_PER_ROW;
            for part in spread(row.content.len(), MAX_PARTS_PER_ROW) {
                let block = &row.content[part];
                if navigation::semantic_source_visible(session, index, block) {
                    descriptors.push((index, part, block));
                }
            }
        }
        let target = navigation::passage_parts(query)
            .filter(|(index, _)| *index < cutoff)
            .and_then(|(index, part)| {
                let row = session
                    .message_at(index)
                    .filter(|row| navigation::visible(session, row))?;
                let block = row.content.get(part)?;
                (navigation::semantic_source_visible(session, index, block)
                    && navigation::passage_id(session, index, part, block).as_deref()
                        == Some(query))
                .then_some((index, part, block))
            });
        if let Some((index, part, _)) = target {
            descriptors.retain(|(row, block, _)| (*row, *block) != (index, part));
        }
        let limit = MAX_SOURCES - usize::from(target.is_some());
        bounded |= descriptors.len() > limit;
        let mut sources = Vec::new();
        let mut unavailable = 0;
        let mut remaining = navigation::SEARCH_BYTES;
        let selected: Vec<_> = spread(descriptors.len(), limit).collect();
        let scan_order = target.into_iter().chain(
            selected
                .iter()
                .rev()
                .zip(&selected)
                .flat_map(|(new, old)| [*new, *old])
                .take(selected.len())
                .map(|idx| descriptors[idx]),
        );
        for (index, part, block) in scan_order {
            authorize()?;
            match source(session, index, part, block, &mut remaining, &authorize)? {
                SourceRead::Ready(source, text) => sources.push(((index, part), (source, text))),
                SourceRead::Limited => bounded = true,
                SourceRead::Unavailable => unavailable += 1,
            }
        }
        sources.sort_by_key(|(idx, _)| *idx);
        let mut sources: Vec<_> = sources.into_iter().map(|(_, source)| source).collect();
        for summary in summaries {
            let text = redact_preview_secrets(&summary.text);
            sources.push((
                Source {
                    id: summary.id.clone(),
                    kind: "fold_summary",
                    bytes: text.len(),
                    redacted: text != summary.text,
                    error: false,
                    artifact: None,
                },
                text,
            ));
        }
        let (sources, texts): (Vec<_>, Vec<_>) = sources.into_iter().unzip();
        let scope_revision = hash(&(
            session.id(),
            session.migration_epoch(),
            cutoff,
            unavailable,
            bounded,
            cutoff
                .checked_sub(1)
                .and_then(|index| session.message_at(index))
                .map(|row| &row.id),
            sources
                .iter()
                .map(|s| (&s.id, s.kind, s.redacted))
                .collect::<Vec<_>>(),
        ))?;
        let mut corpus = Self {
            cutoff,
            scope_revision,
            sources,
            exact: Vec::new(),
            windows: Vec::new(),
            unavailable,
            bounded,
        };
        corpus.prepare(query, &texts);
        Ok(corpus)
    }

    fn prepare(&mut self, query: &str, texts: &[String]) {
        let mut counts = vec![0; self.sources.len()];
        let mut remaining = MAX_WINDOWS;
        let sizes: Vec<_> = self
            .sources
            .iter()
            .zip(texts)
            .enumerate()
            .map(|(index, (source, text))| {
                let exact_span = if let Some(at) = text.find(query) {
                    Some(
                        text.ceil_char_boundary(at.saturating_sub(64))
                            ..text.floor_char_boundary((at + query.len() + 96).min(text.len())),
                    )
                } else if query == source.id
                    || source.id.strip_suffix("#summary") == Some(query)
                    || source
                        .artifact
                        .as_ref()
                        .is_some_and(|(handle, _)| handle == query)
                {
                    Some(0..text.floor_char_boundary(text.len().min(WINDOW_BYTES)))
                } else {
                    None
                };
                if let Some(span) = exact_span.filter(|span| !span.is_empty()) {
                    self.exact.push(Passage::new(index, text, span, true));
                    0
                } else {
                    text.len().div_ceil(WINDOW_BYTES)
                }
            })
            .collect();
        for pass in 0..3 {
            let eligible: Vec<_> = sizes
                .iter()
                .enumerate()
                .filter_map(|(index, size)| (pass < *size).then_some(index))
                .collect();
            for index in spread(eligible.len(), remaining) {
                counts[eligible[index]] += 1;
                remaining -= 1;
            }
        }
        for (index, count) in counts.into_iter().enumerate() {
            let text = &texts[index];
            let mut covered_through = 0;
            for at in spread(text.len().saturating_sub(WINDOW_BYTES) + 1, count) {
                let start = text.ceil_char_boundary(at);
                let end = text.floor_char_boundary((at + WINDOW_BYTES).min(text.len()));
                if start < end {
                    self.bounded |= start > covered_through;
                    covered_through = end;
                    self.windows
                        .push(Passage::new(index, text, start..end, false));
                }
            }
            self.bounded |= sizes[index] > 0 && covered_through < text.len();
        }
    }

    fn exact_first(&self, scores: Option<&[f32]>) -> Vec<&Passage> {
        let mut hits: Vec<_> = self.exact.iter().rev().collect();
        if let Some(scores) = scores {
            let mut indices: Vec<_> = (0..self.windows.len())
                .filter(|&idx| scores[idx] > 0.0)
                .collect();
            indices.sort_by(|&left, &right| {
                scores[right]
                    .total_cmp(&scores[left])
                    .then(right.cmp(&left))
            });
            let mut seen = HashSet::new();
            hits.extend(
                indices
                    .into_iter()
                    .map(|idx| &self.windows[idx])
                    .filter(|hit| seen.insert(hit.source)),
            );
        }
        hits
    }

    fn verify_artifacts(
        &self,
        session: &Session,
        authorize: impl Fn() -> Result<()>,
    ) -> Result<()> {
        let mut verified = HashSet::new();
        for (handle, size) in self
            .sources
            .iter()
            .filter_map(|source| source.artifact.as_ref())
        {
            if verified.insert(handle) {
                authorize()?;
                ensure!(
                    crate::session::verified_context_original(session.id(), handle, *size).is_ok(),
                    "historical artifact changed; restart search without a cursor"
                );
            }
        }
        Ok(())
    }

    fn hit(&self, passage: &Passage) -> Value {
        let source = &self.sources[passage.source];
        let start = passage.span.start;
        let end = passage.span.end;
        let mut hit = json!({
            "source": source.id, "kind": source.kind, "offset": start,
            "excerpt": passage.text, "reason": if passage.exact { "exact" } else { "semantic_candidate" },
            "is_error": source.error, "redacted": source.redacted,
            "historical_status": "unverified",
            "coordinate_space": if source.redacted { "redacted_restore" } else { "original" },
            "byte_range": [start,end], "line_range": passage.lines,
            "source_bytes": source.bytes,
            "restore": {"action":"restore", "source":source.id, "offset":start, "limit":end-start},
        });
        if let Some((handle, _)) = &source.artifact {
            hit["read_result"] = json!({"handle":handle});
        }
        hit
    }

    fn render(
        &self,
        request: &Request,
        ranking_revision: &str,
        ranked: &RankedSearch,
    ) -> Result<(String, bool)> {
        let ranking = ranked.mode();
        let question_trimmed = ranked
            .scored()
            .is_some_and(|scored| scored.question_trimmed);
        let hits = self.exact_first(ranked.scored().map(|scored| scored.scores.as_slice()));
        let revision = hash(&(
            VERSION,
            &self.scope_revision,
            &request.query,
            ranking_revision,
            ranking.name(),
            question_trimmed,
            hits.iter()
                .map(|hit| (hit.source, hit.span.start, hit.span.end, hit.exact))
                .collect::<Vec<_>>(),
        ))?;
        let offset = if let Some(cursor) = &request.cursor {
            ensure!(
                cursor.revision == revision
                    && cursor.ranking == ranking
                    && cursor.offset < hits.len(),
                "semantic cursor is stale; restart search without a cursor"
            );
            cursor.offset
        } else {
            0
        };
        let mut take = request.limit.min(hits.len() - offset);
        loop {
            let end = offset + take;
            let next =
                (end < hits.len()).then(|| Cursor::encode(self.cutoff, end, ranking, &revision));
            let incomplete = self.bounded
                || self.unavailable > 0
                || next.is_some()
                || question_trimmed
                || ranking == Ranking::ExactFallback;
            let matches: Vec<_> = hits[offset..end].iter().map(|hit| self.hit(hit)).collect();
            let output = serde_json::to_string(&json!({
                "historical": navigation::HISTORY, "requested_mode":"semantic", "mode":ranking.name(),
                "fallback":ranked.fallback(), "matches":matches, "next":next,
                "incomplete":incomplete, "scan_limited":self.bounded, "unavailable":self.unavailable,
                "question_trimmed":question_trimmed,
            }))?;
            if output.len() <= navigation::MAX_PAGE {
                return Ok((output, incomplete));
            }
            ensure!(take > 1, "semantic search excerpt exceeds the page limit");
            take -= 1;
        }
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub(super) async fn run(
    call: Arc<BoundCall>,
    input: Value,
    ctx: ToolContext,
) -> Result<ToolOutput> {
    let settings = call
        .semantic
        .clone()
        .context("semantic context search is unavailable on this route")?;
    run_with_score(
        call,
        input,
        ctx,
        settings.revision(),
        settings.timeout(),
        move |windows, query, stopped, queue| {
            context_selection::score(&settings, RANKING_CONTEXT, windows, query, stopped, queue)
                .map(|scored| RankedPassages {
                    scores: scored.scores,
                    queue_ms: scored.queue_ms,
                    question_trimmed: scored.question_trimmed,
                })
        },
    )
    .await
}

type Stopped<'a> = dyn Fn() -> bool + Sync + 'a;

async fn run_with_score(
    call: Arc<BoundCall>,
    input: Value,
    ctx: ToolContext,
    revision: String,
    timeout: Duration,
    score: impl FnOnce(
        &[&str],
        &str,
        &Stopped<'_>,
        &context_selection::QueueTime,
    ) -> Result<RankedPassages, &'static str>
    + Send
    + 'static,
) -> Result<ToolOutput> {
    let started = Instant::now();
    let request = Arc::new(Request::parse(&input)?);
    let cancel = CancelOnDrop(Arc::new(AtomicBool::new(false)));
    let recheck = {
        let call = Arc::clone(&call);
        let ctx = ctx.clone();
        let input = input.clone();
        let stop = Arc::clone(&cancel.0);
        move || {
            ensure!(
                !stop.load(Ordering::Relaxed)
                    && !ctx
                        .graceful_shutdown_signal
                        .as_ref()
                        .is_some_and(|signal| signal.is_set()),
                "semantic search cancelled"
            );
            call.authorize(&ctx, &input)
        }
    };
    recheck()?;
    let boundary = call_cutoff(&call.session, &ctx)?;
    let cutoff = request
        .cursor
        .as_ref()
        .map_or(boundary, |cursor| cursor.cutoff);
    ensure!(
        cutoff <= boundary,
        "semantic cursor is stale; restart search without a cursor"
    );
    let compaction = call.registry.compaction();
    let (corpus, summaries) = {
        let (call, request, recheck, compaction) = (
            Arc::clone(&call),
            Arc::clone(&request),
            recheck.clone(),
            Arc::clone(&compaction),
        );
        tokio::task::spawn_blocking(move || {
            recheck()?;
            let (summaries, bounded) = if call.session.has_native_context_blocks() {
                let manager = compaction.blocking_read();
                recheck()?;
                fold_summaries(&call.session, &manager, cutoff)
            } else {
                (Vec::new(), false)
            };
            let corpus = Corpus::collect(
                &call.session,
                cutoff,
                &summaries,
                bounded,
                &request.query,
                recheck,
            )?;
            Ok::<_, anyhow::Error>((Arc::new(corpus), summaries))
        })
        .await??
    };
    recheck()?;

    let queue = Arc::new(context_selection::QueueTime::default());
    let ranked = if corpus.windows.is_empty() {
        RankedSearch::Exact(None)
    } else if request
        .cursor
        .as_ref()
        .is_some_and(|cursor| cursor.ranking == Ranking::ExactFallback)
    {
        RankedSearch::Exact(Some("continued_exact_fallback"))
    } else {
        let deadline = tokio::time::Instant::now() + timeout;
        let count = corpus.windows.len();
        let (corpus, query, stopped, signal) = (
            Arc::clone(&corpus),
            Arc::clone(&request),
            Arc::clone(&cancel.0),
            ctx.graceful_shutdown_signal.clone(),
        );
        let worker_queue = Arc::clone(&queue);
        let mut scoring = tokio::task::spawn_blocking(move || {
            let should_stop = || {
                stopped.load(Ordering::Relaxed)
                    || tokio::time::Instant::now() >= deadline
                    || signal.as_ref().is_some_and(|signal| signal.is_set())
            };
            if should_stop() {
                return Err("cancelled_or_timeout");
            }
            let windows: Vec<_> = corpus.windows.iter().map(|hit| hit.text.as_str()).collect();
            score(&windows, &query.query, &should_stop, &worker_queue)
        });
        match tokio::time::timeout_at(deadline, &mut scoring).await {
            Ok(Ok(Ok(result)))
                if result.scores.len() == count
                    && result
                        .scores
                        .iter()
                        .all(|score| (0.0..=1.0).contains(score))
                    && result.scores.iter().any(|score| *score > 0.0) =>
            {
                RankedSearch::Neural(result)
            }
            Ok(Ok(Ok(_))) => RankedSearch::Exact(Some("invalid_scores")),
            Ok(Ok(Err(reason))) => RankedSearch::Exact(Some(reason)),
            Ok(Err(_)) => RankedSearch::Exact(Some("scorer_task_failed")),
            Err(_) => {
                scoring.abort();
                RankedSearch::Exact(Some("timeout"))
            }
        }
    };

    let candidates = corpus.windows.len() + corpus.exact.len();
    let effective = ranked.mode().name();
    let fallback_reason = ranked.fallback();
    let queue_ms = ranked
        .scored()
        .map_or_else(|| queue.millis(), |scored| scored.queue_ms);
    let (output, incomplete) = {
        let (call, recheck) = (Arc::clone(&call), recheck.clone());
        tokio::task::spawn_blocking(move || {
            recheck()?;
            corpus.verify_artifacts(&call.session, &recheck)?;
            if !summaries.is_empty() {
                let manager = compaction.blocking_read();
                recheck()?;
                ensure!(
                    fold_summaries(&call.session, &manager, cutoff).0 == summaries,
                    "historical summaries changed; restart search without a cursor"
                );
            }
            corpus.render(&request, &revision, &ranked)
        })
        .await??
    };
    recheck()?;
    let stats = SearchStats {
        effective,
        fallback_reason,
        candidates,
        incomplete,
        elapsed_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        queue_ms,
    };
    context_selection::record_search(&ctx, &input, &output, &stats);
    Ok(ToolOutput::new(output))
}

#[cfg(test)]
#[path = "semantic/tests.rs"]
mod tests;
