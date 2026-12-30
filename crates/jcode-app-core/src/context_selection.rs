//! Only an authorized, live tool or replay boundary may provide candidates.
//! Neither the scorer nor the diagnostic record can resolve a source ID.
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[cfg(feature = "context-scorer")]
mod runtime;
mod work;
pub use work::{Measurement, Work};
mod intent;
pub use intent::CallIntent;
mod trace;
pub use trace::{Decision, Identity, Range, SelectionState, Volumes};
pub(crate) use trace::{SearchStats, record_search};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScoringSettings {
    directory: Option<PathBuf>,
    device: &'static str,
    timeout: Duration,
}

impl ScoringSettings {
    fn deadline_ms(explicit: Option<&str>) -> u64 {
        // Leave one second of the default 3 s foreground budget for the tool
        // and publication. A cold scorer may finish loading after fallback,
        // but its late answer cannot be published. Long benchmarks opt in to
        // both a longer scorer deadline and a longer foreground budget.
        explicit.map_or(2_000, |ms| ms.parse::<u64>().unwrap_or(0).min(120_000))
    }

    pub(crate) fn from_environment() -> Self {
        let device = match jcode_env::var_os("JCODE_CONTEXT_SCORER_DEVICE").as_deref() {
            Some(v) if v == "cpu" => "cpu",
            Some(v) if v == "metal" => "metal",
            Some(_) => "unsupported",
            None if cfg!(all(feature = "context-metal", target_os = "macos")) => "metal",
            None => "cpu",
        };
        let timeout = match jcode_env::var("JCODE_CONTEXT_SCORER_TIMEOUT_MS") {
            Ok(value) => Self::deadline_ms(Some(&value)),
            Err(_) => Self::deadline_ms(None),
        };
        Self {
            directory: jcode_env::var_os("JCODE_CONTEXT_SCORER_DIR")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute()),
            device,
            timeout: Duration::from_millis(timeout),
        }
    }

    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }

    pub(crate) fn revision(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(b"qwen3-base-ea980cb0/raw-last-sum/product-v1/");
        hash.update(self.device.as_bytes());
        if let Some(path) = &self.directory {
            hash.update(path.as_os_str().as_encoded_bytes());
        }
        format!("{:x}", hash.finalize())
    }
}

#[derive(Debug)]
pub(crate) struct Scores {
    pub(crate) scores: Vec<f32>,
    pub(crate) queue_ms: u64,
    pub(crate) elapsed_ms: u64,
    pub(crate) load_ms: u64,
    pub(crate) tokenize_ns: u64,
    pub(crate) prefill_ns: u64,
    pub(crate) evaluate_ns: u64,
    pub(crate) reduce_ns: u64,
    pub(crate) windows: usize,
    pub(crate) tokens: usize,
    pub(crate) question_trimmed: bool,
}

fn valid(scores: &[f32], items: usize) -> bool {
    items > 0
        && scores.len() == items
        && scores
            .iter()
            .all(|x| x.is_finite() && (0.0..=1.0).contains(x))
        && scores.iter().any(|&x| x > 0.0)
}

/// Synchronous facade for blocking workers only. A timed out or cancelled
/// request can never publish an answer from an earlier invocation.
pub(crate) fn score(
    settings: &ScoringSettings,
    context: &str,
    items: &[&str],
    question: &str,
    stopped: &(dyn Fn() -> bool + Sync),
) -> Result<Scores, &'static str> {
    let start = Instant::now();
    if stopped() {
        return Err("cancelled");
    }
    if settings.timeout.is_zero() {
        return Err("timeout");
    }
    if settings.directory.is_none() {
        return Err("no_checkpoint");
    }
    if items.is_empty() || question.trim().is_empty() || items.iter().any(|item| item.is_empty()) {
        return Err("invalid_input");
    }
    if items.len() > 4096
        || context.len() > 2048
        || question.len() > 1024
        || items
            .iter()
            .fold(0usize, |size, item| size.saturating_add(item.len()))
            > 512 * 1024
    {
        return Err("source_limit");
    }
    let result = runtime::submit(start, settings, context, items, question, stopped)?;
    if stopped() {
        return Err("cancelled");
    }
    if start.elapsed() >= settings.timeout {
        return Err("timeout");
    }
    if !valid(&result.scores, items.len()) {
        return Err("invalid_scores");
    }
    Ok(result)
}

#[cfg(not(feature = "context-scorer"))]
mod runtime {
    use super::*;
    pub(super) fn submit(
        _: Instant,
        _: &ScoringSettings,
        _: &str,
        _: &[&str],
        _: &str,
        _: &(dyn Fn() -> bool + Sync),
    ) -> Result<Scores, &'static str> {
        Err("not_compiled")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_deadline_leaves_the_tool_time_to_report_fallback() {
        let deadline = ScoringSettings::deadline_ms;
        assert_eq!(deadline(None), 2_000);
        assert_eq!(deadline(Some("bad")), 0);
        assert_eq!(deadline(Some("60000")), 60_000);
        assert_eq!(deadline(Some("999999")), 120_000);
    }

    #[test]
    fn relative_attention_is_not_a_probability_and_must_be_usable() {
        assert!(valid(&[1.0, 0.77, 0.75], 3));
        assert!(!valid(&[0.0, 0.0], 2));
        assert!(!valid(&[1.0, f32::NAN], 2));
        assert!(!valid(&[f32::INFINITY, 1.0], 2));
        assert!(!valid(&[1.0, -0.5], 2));
        assert!(!valid(&[1.0], 2));
        assert!(!valid(&[], 0));
    }

    #[test]
    fn no_model_load_or_wait_for_a_cancelled_request() {
        let mut settings = ScoringSettings {
            directory: None,
            device: "cpu",
            timeout: Duration::ZERO,
        };
        let run = |s: &ScoringSettings, stop: bool| {
            score(s, "", &["example"], "question", &|| stop).unwrap_err()
        };
        assert_eq!(run(&settings, true), "cancelled");
        assert_eq!(run(&settings, false), "timeout");
        settings.timeout = Duration::from_secs(2);
        assert_eq!(run(&settings, false), "no_checkpoint");
    }
}

#[cfg(test)]
mod stress;
