#![forbid(unsafe_code)]

//! Local Qwen3-1.7B-Base attention scoring over a caller-provided candidate pool.

#[cfg(not(target_os = "macos"))]
extern crate candle_nn_cpu as candle_nn;

mod decoder;
mod input;

use std::{
    path::Path,
    time::{Duration, Instant},
};

use decoder::{Decoder, HEADS, HeadRows, VerifiedCheckpoint};
use input::{Mode, Request, Segment, Window};
use tokenizers::Tokenizer;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Device {
    Cpu,
    Metal,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid or unavailable Qwen3 checkpoint file: {0}")]
    Checkpoint(&'static str),
    #[error("Metal device unavailable")]
    DeviceUnavailable,
    #[error("invalid scorer input: {0}")]
    InvalidInput(&'static str),
    #[error("scorer input exceeds {0}")]
    Limit(&'static str),
    #[error("scoring cancelled")]
    Cancelled,
    #[error("scoring deadline exceeded")]
    Timeout,
    #[error("scorer returned an invalid attention distribution")]
    InvalidOutput,
    #[error("native inference failed: {0}")]
    Inference(#[from] candle_core::Error),
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Timings {
    pub tokenize: Duration,
    pub prefill: Duration,
    pub score: Duration,
    pub reduce: Duration,
    pub windows: usize,
    pub prefill_tokens: usize,
    pub question_tokens: usize,
}

#[derive(Debug)]
pub struct Output {
    /// One row per question, with one relative score per original item.
    pub scores: Vec<Vec<f32>>,
    pub timings: Timings,
}

pub struct Model {
    tokenizer: Tokenizer,
    decoder: Decoder,
}

impl Model {
    /// Load the pinned checkpoint from ordinary local files. Both devices use
    /// FP32 inference. See the crate README for the revision and expected files.
    pub fn load(directory: &Path, device: Device) -> Result<Self, Error> {
        Self::load_with_mlp_precision(directory, device, candle_core::DType::F32)
    }

    /// Load a Metal model with FP16 MLP computation in layers 0 through 17.
    /// Attention and all residual streams use FP32.
    pub fn load_metal_mixed_precision(directory: &Path) -> Result<Self, Error> {
        Self::load_with_mlp_precision(directory, Device::Metal, candle_core::DType::F16)
    }

    fn load_with_mlp_precision(
        directory: &Path,
        device: Device,
        mlp_precision: candle_core::DType,
    ) -> Result<Self, Error> {
        let device = match device {
            Device::Cpu => candle_core::Device::Cpu,
            Device::Metal => {
                #[cfg(all(feature = "metal", target_os = "macos"))]
                {
                    candle_core::Device::new_metal(0).map_err(|_| Error::DeviceUnavailable)?
                }
                #[cfg(not(all(feature = "metal", target_os = "macos")))]
                return Err(Error::DeviceUnavailable);
            }
        };

        let checkpoint = VerifiedCheckpoint::new(directory)?;
        let tokenizer = checkpoint.tokenizer()?;
        let decoder = Decoder::load(&checkpoint, device, mlp_precision)?;
        Ok(Self { tokenizer, decoder })
    }

    /// Score caller-supplied items in input order, with a 45-second deadline.
    pub fn score(
        &self,
        context: &str,
        items: &[&str],
        questions: &[&str],
        stopped: &dyn Fn() -> bool,
    ) -> Result<Output, Error> {
        self.score_with_timeout(context, items, questions, Duration::from_secs(45), stopped)
    }

    pub fn score_with_timeout(
        &self,
        context: &str,
        items: &[&str],
        questions: &[&str],
        timeout: Duration,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Output, Error> {
        let started = Instant::now();
        let check = || {
            if stopped() {
                Err(Error::Cancelled)
            } else if started.elapsed() >= timeout {
                Err(Error::Timeout)
            } else {
                Ok(())
            }
        };
        let request = Request::new(
            &self.tokenizer,
            context,
            items,
            questions,
            Mode::Product,
            &check,
        )?;
        self.evaluate(&request, true, started.elapsed(), &check)
    }

    fn evaluate(
        &self,
        request: &Request,
        reuse: bool,
        tokenize: Duration,
        check: &dyn Fn() -> Result<(), Error>,
    ) -> Result<Output, Error> {
        let mut timings = Timings {
            tokenize,
            ..Timings::default()
        };
        let mut scores = vec![vec![0.0; request.segments.len()]; request.questions.len()];
        let mut masses =
            vec![vec![[0.0; HEADS.len()]; request.segments.len()]; request.questions.len()];
        let mut finalists = vec![Vec::new(); request.questions.len()];
        for window in &request.windows {
            check()?;
            let prefix = request.prefix(window);
            let cache = if reuse {
                let start = Instant::now();
                let cache = self.decoder.prefill(&prefix, check)?;
                timings.prefill += start.elapsed();
                Some(cache)
            } else {
                None
            };
            timings.windows += 1;
            timings.prefill_tokens +=
                prefix.len() * if reuse { 1 } else { request.questions.len() };
            for (i, question) in request.questions.iter().enumerate() {
                let start = Instant::now();
                let rows = if let Some(cache) = &cache {
                    self.decoder.question(&question.ids, Some(cache), check)?
                } else {
                    let ids: Vec<_> = prefix.iter().chain(&question.ids).copied().collect();
                    self.decoder.question(&ids, None, check)?
                };
                timings.score += start.elapsed();
                timings.question_tokens += question.ids.len();
                let start = Instant::now();
                let row = &mut masses[i][window.segments.clone()];
                sum_segment_masses(
                    &rows,
                    request.context.ids.len(),
                    request.segments(window),
                    row,
                )?;
                if request.is_multi_window_product() {
                    reduce(row, &mut scores[i][window.segments.clone()])?;
                    let available = input::WINDOW_TOKENS / request.windows.len();
                    shortlist(request, window, &scores[i], available, &mut finalists[i]);
                }
                timings.reduce += start.elapsed();
            }
        }
        let mut item_scores = vec![vec![0.0; request.item_count]; request.questions.len()];
        for (i, row) in masses.iter().enumerate() {
            check()?;
            let start = Instant::now();
            reduce(row, &mut scores[i])?;
            for (segment, score) in request.segments.iter().zip(&scores[i]) {
                item_scores[i][segment.item] = f32::max(item_scores[i][segment.item], *score);
            }
            timings.reduce += start.elapsed();
            if !finalists[i].is_empty() {
                self.rescore_finalists(
                    request,
                    i,
                    &mut finalists[i],
                    &mut item_scores[i],
                    &mut timings,
                    check,
                )?;
            }
        }
        check()?;
        Ok(Output {
            scores: item_scores,
            timings,
        })
    }

    fn rescore_finalists(
        &self,
        request: &Request,
        question: usize,
        segments: &mut [usize],
        scores: &mut [f32],
        timings: &mut Timings,
        check: &dyn Fn() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let start = Instant::now();
        segments.sort_unstable();
        let mut ids = request.context.ids.clone();
        let segments: Vec<_> = segments
            .iter()
            .map(|&index| &request.segments[index])
            .collect();
        for segment in &segments {
            ids.extend_from_slice(request.segment_ids(segment));
        }
        timings.windows += 1;
        timings.prefill_tokens += ids.len();
        let cache = self.decoder.prefill(&ids, check)?;
        timings.prefill += start.elapsed();
        let start = Instant::now();
        let tail = &request.questions[question].ids;
        let rows = self.decoder.question(tail, Some(&cache), check)?;
        timings.score += start.elapsed();
        timings.question_tokens += tail.len();
        let start = Instant::now();
        let mut masses = vec![[0.0; HEADS.len()]; segments.len()];
        sum_segment_masses(
            &rows,
            request.context.ids.len(),
            segments.iter().copied(),
            &mut masses,
        )?;
        let mut rescored = vec![0.0; segments.len()];
        reduce(&masses, &mut rescored)?;
        let floor = rescored.iter().copied().fold(1.0, f32::min);
        for value in scores.iter_mut() {
            *value *= 0.5 * floor;
        }
        for (segment, score) in segments.iter().zip(rescored) {
            scores[segment.item] = scores[segment.item].max(score);
        }
        timings.reduce += start.elapsed();
        Ok(())
    }
}

fn sum_segment_masses<'a>(
    rows: &HeadRows,
    mut start: usize,
    segments: impl IntoIterator<Item = &'a Segment>,
    masses: &mut [[f32; HEADS.len()]],
) -> Result<(), Error> {
    for (segment, mass) in segments.into_iter().zip(masses) {
        let end = start + segment.tokens.len();
        for (i, row) in rows.iter().enumerate() {
            let probabilities = row.get(start..end).ok_or(Error::InvalidOutput)?;
            mass[i] = probabilities.iter().sum();
        }
        start = end;
    }
    Ok(())
}

fn reduce(masses: &[[f32; HEADS.len()]], scores: &mut [f32]) -> Result<(), Error> {
    let mut totals = [0.0; HEADS.len()];
    for mass in masses {
        for (sum, &value) in totals.iter_mut().zip(mass) {
            if !value.is_finite() || value < 0.0 {
                return Err(Error::InvalidOutput);
            }
            *sum += value;
        }
    }
    for (score, mass) in scores.iter_mut().zip(masses) {
        *score = mass
            .iter()
            .zip(totals)
            .map(|(&value, total)| value / total.max(1e-9))
            .sum::<f32>()
            / HEADS.len() as f32;
    }
    let peak = scores.iter().copied().fold(0.0, f32::max);
    if peak <= 0.0 || !peak.is_finite() {
        return Err(Error::InvalidOutput);
    }
    for score in scores {
        *score /= peak.max(1e-9);
    }
    Ok(())
}

fn shortlist(
    request: &Request,
    window: &Window,
    scores: &[f32],
    mut budget: usize,
    finalists: &mut Vec<usize>,
) {
    let mut indices: Vec<_> = window.segments.clone().collect();
    indices.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]).then(a.cmp(&b)));
    let mut seen = vec![false; request.item_count];
    for index in indices {
        let segment = &request.segments[index];
        let len = segment.tokens.len();
        if !seen[segment.item] && len <= budget {
            finalists.push(index);
            seen[segment.item] = true;
            budget -= len;
        }
    }
}

#[cfg(test)]
mod tests;
