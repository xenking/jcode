use super::{Decision, Scores};
use serde::Serialize;

/// Offline timing only, separate from the bounded public decision. No scores or text.
#[derive(Default, Serialize)]
pub struct Work {
    pub items: usize,
    pub scoring_ns: u64,
    pub queue_ms: u64,
    pub inference_ms: u64,
    pub load_ms: u64,
    pub tokenize_ns: u64,
    pub prefill_ns: u64,
    pub evaluate_ns: u64,
    pub reduce_ns: u64,
    pub render_ns: u64,
    pub windows: usize,
    pub tokens: usize,
    pub question_trimmed: bool,
}

impl Work {
    pub(crate) fn record(&mut self, scores: &Scores) {
        self.queue_ms = scores.queue_ms;
        self.inference_ms = scores.elapsed_ms;
        self.load_ms = scores.load_ms;
        self.tokenize_ns = scores.tokenize_ns;
        self.prefill_ns = scores.prefill_ns;
        self.evaluate_ns = scores.evaluate_ns;
        self.reduce_ns = scores.reduce_ns;
        self.windows = scores.windows;
        self.tokens = scores.tokens;
        self.question_trimmed = scores.question_trimmed;
    }
}
#[doc(hidden)]
pub struct Measurement {
    pub decision: Decision,
    pub work: Work,
}
