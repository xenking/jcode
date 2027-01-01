use super::{Agent, CompactionManager, READER, REQUIRED, Surface, permits};
use crate::compaction::native_context::{ColdResumeApplied, ColdResumeDraft};
use crate::context_selection::{
    Decision, Identity, Range, ScoringSettings, SelectionState, Volumes, score,
};
use crate::tool::interactive;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

const GOAL_BYTES: usize = 1024;
// The scorer already bounds its configurable deadline (including cold load
// and queue wait). Let its timeout result reach the main task for accounting.
fn outer_deadline(scorer: Duration) -> Duration {
    (scorer + Duration::from_millis(250)).max(Duration::from_secs(5))
}

pub(super) struct UserGoal {
    index: usize,
    id: String,
    text: String,
}

pub(in crate::agent) struct Pending {
    draft: ColdResumeDraft,
    goal: UserGoal,
    domain: [u8; 32],
    boundary: Boundary,
    settings: ScoringSettings,
    stopped: Arc<dyn Fn() -> bool + Send + Sync>,
}

pub(in crate::agent) struct Ranked {
    draft: ColdResumeDraft,
    domain: [u8; 32],
    boundary: Boundary,
    settings: ScoringSettings,
    stopped: Arc<dyn Fn() -> bool + Send + Sync>,
    selected: Vec<usize>,
    method: &'static str,
    reason: Option<&'static str>,
    queue_ms: u64,
    elapsed_ms: u64,
    goal_id: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Boundary {
    Expired(SystemTime),
    Domain(crate::kv_cache_monitor::MissReason),
    Compaction,
}

impl Boundary {
    fn id(&self) -> &'static str {
        match self {
            Self::Expired(_) => "cache_expired",
            Self::Domain(reason) => reason.id(),
            Self::Compaction => "prefix_rewritten",
        }
    }
}

impl Agent {
    pub(in crate::agent) fn context_projection_allowed(&self) -> bool {
        self.context_surface() == Some(Surface::Stages)
            && self.advertised_context_tool(super::NAME)
            && self.advertised_context_tool(READER)
            && self.session.migration_lease_block().is_none()
    }

    pub(in crate::agent) fn note_cold_resume_goal(&mut self, index: usize, id: &str, text: &str) {
        let enabled = self.context_runtime.config.as_ref().is_some_and(|config| {
            if config.providers.is_empty() && config.models.is_empty() {
                return config.native_cold_resume && config.native_context.fold();
            }
            let route = config.resolve(Some(self.provider.name()), Some(&self.provider.model()));
            route.native_cold_resume && route.native_context.fold()
        });
        if !enabled {
            self.context_runtime.cold_goal = None;
            return;
        }
        let text = text.trim();
        self.context_runtime.cold_goal = (!text.is_empty()).then(|| UserGoal {
            index,
            id: id.to_owned(),
            text: text[..text.floor_char_boundary(GOAL_BYTES.min(text.len()))].to_owned(),
        });
    }

    pub(super) fn cold_resume_enabled(&self, manager: &CompactionManager) -> bool {
        manager.effective_config().native_cold_resume
            && manager.effective_config().native_context.fold()
            && self.context_projection_allowed()
            && self.advertised_context_tool(super::TRANSCRIPT)
    }

    pub(super) fn cold_resume_domain(&self) -> Option<[u8; 32]> {
        let Ok(bytes) = serde_json::to_vec(&self.request_cache_domain()) else {
            crate::logging::warn("Cold resume deferred: unable to encode cache domain");
            return None;
        };
        Some(Sha256::digest(bytes).into())
    }

    fn cold_resume_boundary(
        &self,
        manager: &CompactionManager,
        now: SystemTime,
        ttl: Option<u64>,
    ) -> Option<Boundary> {
        if let Some(reason) = self.request_cache_domain_switch() {
            return Some(Boundary::Domain(reason));
        }
        if let Some(response) = manager.expired_cache_response(now, ttl) {
            return Some(Boundary::Expired(response));
        }
        manager
            .prefix_rewritten_since_response()
            .then_some(Boundary::Compaction)
    }

    pub(in crate::agent) fn prepare_cold_resume(
        &mut self,
        manager: &CompactionManager,
        now: SystemTime,
        ttl: Option<u64>,
    ) -> Option<Pending> {
        let goal = self.context_runtime.cold_goal.take()?;
        if !self.cold_resume_enabled(manager)
            || self.is_graceful_shutdown()
            || interactive::has_pending(self.session.id())
        {
            return None;
        }
        let boundary = self.cold_resume_boundary(manager, now, ttl)?;
        let domain = self.cold_resume_domain()?;
        let limit = manager.cold_resume_request_limit(&mut self.session, now, ttl);
        let draft =
            manager.prepare_cold_resume(&mut self.session, goal.index, &goal.id, domain, limit)?;
        let signal = self.graceful_shutdown_signal();
        let observer = self.server_turn_observer();
        let identity = observer.snapshot().1?;
        let sid = self.session.id().to_owned();
        let stopped = Arc::new(move || {
            signal.is_set()
                || observer.snapshot().1.as_ref() != Some(&identity)
                || crate::turn_cancel_registry::current_interruption_reason(&sid).is_some()
                || interactive::has_pending(&sid)
                || REQUIRED.iter().any(|tool| !permits(&sid, tool))
        });
        Some(Pending {
            draft,
            goal,
            domain,
            boundary,
            settings: self.context_runtime.ranking_settings(self),
            stopped,
        })
    }

    pub(in crate::agent) fn apply_cold_resume(
        &mut self,
        manager: &mut CompactionManager,
        ranked: Option<Ranked>,
    ) {
        let Some(ranked) = ranked else { return };
        let now = SystemTime::now();
        let ttl = self.cache_expiry_ttl_secs(manager);
        if (ranked.stopped)()
            || !self.cold_resume_enabled(manager)
            || self.cold_resume_domain() != Some(ranked.domain)
            || self.context_runtime.ranking_settings(self) != ranked.settings
            || self.cold_resume_boundary(manager, now, ttl) != Some(ranked.boundary)
        {
            return;
        }
        let limit = manager.cold_resume_request_limit(&mut self.session, now, ttl);
        let candidate_count = ranked.draft.candidates.len();
        if ranked.selected.is_empty() {
            // A confirmed holdout supersedes an older goal in this domain.
            // Timeouts are inconclusive and leave the warm projection intact.
            if ranked.reason != Some("timeout")
                && manager.refresh_cold_resume(&mut self.session, None)
            {
                self.reset_context_projection_continuation(manager);
            }
            if Decision::enabled() {
                ranked.record_holdout(self.session.id());
            }
            return;
        }
        match manager.apply_cold_resume(
            &mut self.session,
            ranked.draft,
            ranked.domain,
            limit,
            &ranked.selected,
            || !(ranked.stopped)(),
        ) {
            Ok(applied) if !applied.is_empty() => {
                self.reset_context_projection_continuation(manager);
                crate::logging::debug(&format!(
                    "Cold resume applied ({}, {})",
                    ranked.boundary.id(),
                    ranked.method,
                ));
                if Decision::enabled() {
                    let stats = Trace {
                        goal_id: &ranked.goal_id,
                        candidates: candidate_count,
                        method: ranked.method,
                        reason: ranked.reason,
                        queue_ms: ranked.queue_ms,
                        elapsed_ms: ranked.elapsed_ms,
                    };
                    for excerpt in applied {
                        stats.record(self.session.id(), excerpt);
                    }
                }
            }
            Ok(_) => {}
            Err(_) => crate::logging::warn("Cold resume deferred: unable to persist projection"),
        }
    }

    pub(in crate::agent) fn reset_context_projection_continuation(
        &mut self,
        manager: &mut CompactionManager,
    ) {
        manager.clear_observed_input_tokens();
        self.provider.reset_request_continuation();
        self.provider_session_id = None;
        self.session.forget_provider_session();
        self.cache_tracker.reset();
        self.kv_cache_monitor.reset_for_compaction();
    }
}

impl Pending {
    pub(in crate::agent) async fn rank(self) -> Option<Ranked> {
        struct CancelOnDrop(Arc<AtomicBool>);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let cancelled = CancelOnDrop(Arc::new(AtomicBool::new(false)));
        let flag = cancelled.0.clone();
        match tokio::time::timeout(
            outer_deadline(self.settings.timeout()),
            tokio::task::spawn_blocking(move || self.rank_blocking(&flag)),
        )
        .await
        {
            Ok(Ok(ranked)) => ranked,
            Ok(Err(error)) => {
                crate::logging::warn(&format!("Cold resume ranking task failed: {error}"));
                None
            }
            Err(_) => {
                crate::logging::debug("Cold resume ranking timed out");
                None
            }
        }
    }

    fn rank_blocking(self, cancelled: &AtomicBool) -> Option<Ranked> {
        let stopped = || cancelled.load(Ordering::Relaxed) || (self.stopped)();
        let items: Vec<_> = self
            .draft
            .candidates
            .iter()
            .map(|item| item.text.as_str())
            .collect();
        let started = Instant::now();
        let lexical = lexical_scores(&items, &self.goal.text);
        let (attention, method, reason, queue_ms) = if !needs_history(&lexical, &self.goal.text) {
            (None, "stock", Some("no_history_signal"), 0)
        } else {
            let queue = crate::context_selection::QueueTime::default();
            match score(
                &self.settings,
                "Historical tool output from completed work. Prefer evidence relevant to the current question.",
                &items,
                &self.goal.text,
                &stopped,
                &queue,
            ) {
                Ok(scored) => (
                    Some(scored.scores),
                    "attention_and_lexical",
                    None,
                    scored.queue_ms,
                ),
                Err("cancelled") => return None,
                Err("timeout") => (None, "stock", Some("timeout"), queue.millis()),
                Err(reason) => (None, "lexical", Some(reason), queue.millis()),
            }
        };
        if stopped() {
            return None;
        }
        let selected = if method == "stock" {
            Vec::new()
        } else {
            select_indices(&lexical, attention.as_deref())
        };
        Some(Ranked {
            draft: self.draft,
            domain: self.domain,
            boundary: self.boundary,
            settings: self.settings,
            stopped: self.stopped,
            selected,
            method,
            reason,
            queue_ms,
            elapsed_ms: started.elapsed().as_millis() as u64,
            goal_id: self.goal.id,
        })
    }
}

impl Ranked {
    // There is no selected source. Bind this decision only to the new user
    // row, with no preview, source reference, or claimed savings.
    fn record_holdout(&self, sid: &str) {
        Decision {
            schema: "context_selection_v1".into(),
            identity: Identity::for_replay(
                sid,
                &self.goal_id,
                "cold_resume",
                &self.settings.revision(),
                "unchanged",
            ),
            state: SelectionState::Holdout,
            phase: "cold_resume".into(),
            requested: "attention_and_lexical".into(),
            effective: "stock".into(),
            fallback_reason: Some(self.reason.unwrap_or("no_relevant_excerpt").into()),
            fallback_applied: false,
            volumes: Volumes {
                units: "bytes".into(),
                method: "utf8_source_excerpt".into(),
                original: None,
                stock: Some(0),
                shown: 0,
                saved_vs_stock: Some(0),
                hypothetical_savings: None,
            },
            candidates: self.draft.candidates.len(),
            omitted: None,
            incomplete_source: true,
            map_truncated: false,
            available: false,
            queue_ms: self.queue_ms,
            elapsed_ms: self.elapsed_ms,
            ranges: Vec::new(),
        }
        .record();
    }
}

struct Trace<'a> {
    goal_id: &'a str,
    candidates: usize,
    method: &'static str,
    reason: Option<&'static str>,
    queue_ms: u64,
    elapsed_ms: u64,
}

impl Trace<'_> {
    fn record(&self, sid: &str, applied: ColdResumeApplied) {
        let representation = format!("{}:{}:{}", self.goal_id, applied.range[0], applied.range[1]);
        Decision {
            schema: "context_selection_v1".into(),
            identity: Identity::for_replay(
                sid,
                &applied.row_id,
                &applied.tool_call_id,
                &applied.source_revision,
                &representation,
            ),
            state: if self.reason.is_some() {
                SelectionState::Fallback
            } else {
                SelectionState::Applied
            },
            phase: "cold_resume".into(),
            requested: "attention_and_lexical".into(),
            effective: self.method.into(),
            fallback_reason: self.reason.map(str::to_owned),
            fallback_applied: self.reason.is_some(),
            volumes: Volumes {
                units: "bytes".into(),
                method: "utf8_source_excerpt".into(),
                original: None,
                stock: Some(0),
                shown: applied.body_bytes,
                saved_vs_stock: Some(-(applied.body_bytes as i64)),
                hypothetical_savings: None,
            },
            candidates: self.candidates,
            omitted: None,
            incomplete_source: true,
            map_truncated: true,
            available: true,
            queue_ms: self.queue_ms,
            elapsed_ms: self.elapsed_ms,
            ranges: vec![Range {
                original_lines: applied.range,
                source_bytes: None,
                file_line: None,
                shown_lines: None,
                reason: self.method.into(),
                rank: None,
            }],
        }
        .record();
    }
}

fn terms(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|term| term.chars().count() >= 3)
        .map(str::to_lowercase)
}

// Attention is relative to the supplied candidates. A sharp peak can be
// entirely unrelated to the question. Before automatically reintroducing
// old data, require an anchored match or a reference to the past.
// Explicit semantic searches do not use this gate.
fn needs_history(lexical: &[f32], question: &str) -> bool {
    lexical.iter().any(|&v| v > 0.0) || history_cue(question)
}

fn history_cue(question: &str) -> bool {
    let lower = question.trim_start().to_lowercase();
    [
        "what caused ",
        "how did ",
        "what did ",
        "why did ",
        "what was ",
        "which was ",
    ]
    .iter()
    .any(|phrase| lower.starts_with(phrase))
        || terms(question).any(|term| {
            matches!(
                term.as_str(),
                "previous"
                    | "previously"
                    | "earlier"
                    | "prior"
                    | "history"
                    | "recall"
                    | "recover"
                    | "restore"
                    | "remember"
                    | "before"
                    | "originally"
                    | "\u{440}\u{430}\u{43d}\u{44c}\u{448}\u{435}"
                    | "\u{440}\u{430}\u{43d}\u{435}\u{435}"
                    | "\u{43d}\u{430}\u{43f}\u{43e}\u{43c}\u{43d}\u{438}"
                    | "\u{432}\u{441}\u{43f}\u{43e}\u{43c}\u{43d}\u{438}"
                    | "\u{438}\u{441}\u{442}\u{43e}\u{440}\u{438}\u{438}"
            )
        })
}

fn lexical_scores(items: &[&str], question: &str) -> Vec<f32> {
    let queries: HashSet<_> = terms(question)
        .filter(|term| {
            !matches!(
                term.as_str(),
                "the"
                    | "and"
                    | "for"
                    | "that"
                    | "this"
                    | "was"
                    | "with"
                    | "are"
                    | "what"
                    | "how"
                    | "where"
                    | "which"
                    | "can"
                    | "you"
                    | "there"
                    | "\u{447}\u{442}\u{43e}"
                    | "\u{43a}\u{430}\u{43a}"
                    | "\u{438}\u{43b}\u{438}"
                    | "\u{433}\u{434}\u{435}"
                    | "\u{434}\u{43b}\u{44f}"
                    | "\u{44d}\u{442}\u{43e}"
            )
        })
        .collect();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    let overlaps: Vec<Vec<&str>> = items
        .iter()
        .map(|item| {
            let matches: HashSet<_> = terms(item)
                .filter_map(|term| queries.get(&term).map(String::as_str))
                .collect();
            for &term in &matches {
                *counts.entry(term).or_default() += 1;
            }
            let mut matches: Vec<_> = matches.into_iter().collect();
            matches.sort_unstable();
            matches
        })
        .collect();
    let history = history_cue(question);
    overlaps
        .into_iter()
        .map(|mut matches| {
            matches.retain(|term| counts[term] * 2 <= items.len().max(2));
            // A single ordinary noun can match an unrelated prior topic.
            // Keep single-term anchors only for explicit recall or code IDs.
            if !history && let [term] = matches.as_slice() {
                let identifier = term.contains('_')
                    || (term.bytes().any(|b| b.is_ascii_digit())
                        && term.bytes().any(|b| b.is_ascii_alphabetic()));
                if !identifier {
                    return 0.0;
                }
            }
            matches
                .into_iter()
                .filter_map(|term| counts.get(term))
                .map(|&count| (items.len() as f32 / count as f32).ln().max(0.1))
                .sum()
        })
        .collect()
}

fn select_indices(lexical: &[f32], attention: Option<&[f32]>) -> Vec<usize> {
    let peak = lexical.iter().copied().fold(0.0, f32::max);
    let attention_peak = attention.map(|scores| scores.iter().copied().fold(0.0, f32::max));
    let attention_mean = attention.map(|scores| scores.iter().sum::<f32>() / scores.len() as f32);
    let mut ranks: Vec<_> = lexical
        .iter()
        .enumerate()
        .filter_map(|(index, lexical)| {
            let attention = attention.map_or(0.0, |scores| scores[index]);
            if *lexical > 0.0 && *lexical >= peak * 0.6 {
                return Some((index, *lexical / peak + attention));
            }
            let separated = attention_mean
                .zip(attention_peak)
                .is_some_and(|(mean, peak)| attention >= mean + 0.05 && attention >= peak * 0.9);
            (peak == 0.0 && separated).then_some((index, attention))
        })
        .collect();
    ranks.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranks.into_iter().map(|(index, _)| index).take(24).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_resume_reports_the_scorer_deadline_before_the_outer_guard() {
        assert_eq!(outer_deadline(Duration::ZERO), Duration::from_secs(5));
        assert_eq!(
            outer_deadline(Duration::from_secs(60)),
            Duration::from_millis(60_250)
        );
    }

    #[test]
    fn cold_resume_ignores_relative_attention_without_a_history_signal() {
        let samples = ["the atlas server", "a stale worker", "current decision"];
        let scores = lexical_scores(&samples, "Where is the closest glacier?");
        assert!(!needs_history(&scores, "Where is the closest glacier?"));
        assert!(!needs_history(&scores, "Is there a permit?"));
        assert!(needs_history(&scores, "Recover the omitted identifier."));
        assert!(needs_history(
            &scores,
            "\u{41d}\u{430}\u{43f}\u{43e}\u{43c}\u{43d}\u{438} \u{43a}\u{43e}\u{434}"
        ));
        let goal = "Is the server running?";
        assert!(!needs_history(&lexical_scores(&samples, goal), goal));
        let goal = "What caused our timeout?";
        let no_overlap = lexical_scores(&samples, goal);
        assert_eq!(no_overlap, [0.0; 3]);
        assert!(needs_history(&no_overlap, goal));
        assert_eq!(select_indices(&no_overlap, Some(&[0.03, 0.91, 0.06])), [1]);
        let goal = "Which atlas server?";
        assert!(needs_history(&lexical_scores(&samples, goal), goal));
        let goal = "Explain E0423";
        assert!(needs_history(
            &lexical_scores(&["error E0423", "current"], goal),
            goal
        ));
    }

    #[test]
    fn two_goals_select_different_exact_evidence_and_empty_overlap_abstains() {
        let samples = [
            "validation for orchidcluster recorded PINK-42",
            "validation for forestcache recorded GREEN-15",
            "checklist uses current decision",
            "diagnostics completed successfully",
        ];
        for (goal, expected) in [
            ("What is the validation for orchidcluster?", vec![0]),
            ("What is the validation for forestcache?", vec![1]),
            ("Does the glacier exist?", vec![]),
        ] {
            assert_eq!(
                select_indices(&lexical_scores(&samples, goal), None),
                expected
            );
        }
        assert_eq!(select_indices(&[0.0; 3], Some(&[0.03, 0.91, 0.06])), [1]);
        assert!(select_indices(&[0.0; 3], Some(&[0.9, 0.9, 0.9])).is_empty());
    }
}
