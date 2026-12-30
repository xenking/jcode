use super::{TokenFamily, ToolOutput, Value, estimate_text};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

mod extract;

const MAX_CANDIDATES: usize = 1024;
const MAX_SHOWN_ROW_BYTES: usize = 512;
const MAX_SPANS: usize = 512;

#[derive(Clone, Copy)]
pub(in crate::tool::registry) enum Method {
    Lexical,
    Neural,
    Hybrid,
}

pub(in crate::tool::registry) struct Span {
    pub first: usize,
    pub last: usize,
    pub file_line: Option<usize>,
    pub shown: Option<(usize, usize)>,
    pub reason: &'static str,
    pub rank: Option<usize>,
}

pub(in crate::tool::registry) struct Rendered {
    pub body: String,
    pub spans: Vec<Span>,
    pub incomplete: bool,
    pub candidates: usize,
}

#[derive(Clone, Copy)]
struct DisplayRow {
    reason: &'static str,
    rank: Option<usize>,
    file_line: Option<usize>,
}

impl DisplayRow {
    fn structural(reason: &'static str) -> Self {
        Self {
            reason,
            rank: None,
            file_line: None,
        }
    }
}

struct Candidate {
    row: usize,
    end: usize,
    file_line: Option<usize>,
    file: Option<usize>,
    diversity_group: Option<usize>,
    content_offset: usize,
    headers: Vec<usize>,
    item: String,
}

pub(in crate::tool::registry) struct Pool<'a> {
    text: std::borrow::Cow<'a, str>,
    lines: Vec<Range<usize>>,
    candidates: Vec<Candidate>,
    mandatory: Vec<usize>,
    status: Option<String>,
    source_incomplete: bool,
    total_candidates: usize,
    shown_limit: usize,
    label: &'static str,
}

impl<'a> Pool<'a> {
    // Called only after stock Digest::from_output accepts the original output.
    pub(in crate::tool::registry) fn extract(
        name: &str,
        input: &Value,
        output: &'a ToolOutput,
        stock_body: &str,
    ) -> Option<Self> {
        let text = if output
            .output
            .contains(|c| matches!(c, '\x1b' | '\u{0080}'..='\u{009f}'))
        {
            let clean = crate::message::strip_ansi_escape_sequences(&output.output);
            if output.output.lines().count() != clean.lines().count() {
                return None;
            }
            std::borrow::Cow::Owned(clean)
        } else {
            std::borrow::Cow::Borrowed(output.output.as_str())
        };
        let start = text.as_ptr() as usize;
        let lines = text
            .lines()
            .map(|line| {
                let begin = line.as_ptr() as usize - start;
                begin..begin + line.len()
            })
            .collect();
        let mut pool = Self {
            text,
            lines,
            candidates: Vec::new(),
            mandatory: Vec::new(),
            status: None,
            source_incomplete: false,
            total_candidates: 0,
            shown_limit: 6,
            label: "rendered match lines",
        };
        match name {
            "agentgrep" => pool.agentgrep(input)?,
            "bash" => pool.bash(input, stock_body)?,
            "bg" => pool.background(input, output, stock_body)?,
            "batch" => pool.batch(input)?,
            "codemode" => pool.codemode(output)?,
            _ => return None,
        }
        if pool.candidates.is_empty() {
            return None;
        }
        pool.total_candidates = pool.candidates.len();
        if pool.candidates.len() > MAX_CANDIDATES {
            let last = pool.candidates.len() - 1;
            let mut next = 0;
            let mut kept = 0;
            pool.candidates = pool
                .candidates
                .into_iter()
                .enumerate()
                .filter_map(|(index, row)| {
                    if index != next {
                        return None;
                    }
                    kept += 1;
                    next = kept * last / (MAX_CANDIDATES - 1);
                    Some(row)
                })
                .collect();
        }
        for candidate in &mut pool.candidates {
            if let Some(file) = candidate.file {
                let path = &pool.text[pool.lines[file].clone()];
                if path.len() <= MAX_SHOWN_ROW_BYTES {
                    candidate.item.push_str(path);
                    candidate.item.push('\n');
                }
            }
            for &header in &candidate.headers {
                let line = &pool.text[pool.lines[header].clone()];
                if line.starts_with("    - ") && line.len() <= MAX_SHOWN_ROW_BYTES {
                    candidate.item.push_str(line);
                    candidate.item.push('\n');
                }
            }
            let start = pool.lines[candidate.row].start;
            let end = pool.lines[candidate.end - 1].end;
            candidate.item.push_str(&pool.text[start..end]);
        }
        Some(pool)
    }

    fn line(&self, index: usize) -> &str {
        &self.text[self.lines[index].clone()]
    }

    fn push(
        &mut self,
        row: usize,
        file_line: Option<usize>,
        file: Option<usize>,
        headers: Vec<usize>,
    ) {
        self.candidates.push(Candidate {
            row,
            end: row + 1,
            file_line,
            file,
            diversity_group: file,
            content_offset: 0,
            headers,
            item: String::new(),
        });
    }

    pub(in crate::tool::registry) fn items(&self) -> Vec<&str> {
        self.candidates
            .iter()
            .map(|candidate| candidate.item.as_str())
            .collect()
    }

    pub(in crate::tool::registry) fn render(
        &self,
        goal: &str,
        mode: Method,
        neural: Option<&[f32]>,
        family: TokenFamily,
        budget: usize,
    ) -> Option<Rendered> {
        let lexical = if matches!(mode, Method::Lexical | Method::Hybrid) {
            jcode_base::memory::lexical_evidence(goal, &self.items())
        } else {
            Vec::new()
        };
        let lexical_scores: Vec<_> = lexical.iter().map(|&(score, _)| score).collect();
        let order = |scores: &[f32]| {
            let mut order: Vec<_> = (0..scores.len()).collect();
            order.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]).then(a.cmp(&b)));
            order
        };
        let neural = match mode {
            Method::Lexical => &[][..],
            Method::Neural | Method::Hybrid => neural.filter(|scores| {
                scores.len() == self.candidates.len()
                    && scores.iter().all(|score| score.is_finite())
            })?,
        };
        let (order, scores) = match mode {
            Method::Lexical => (order(&lexical_scores), lexical_scores),
            Method::Neural => (order(neural), neural.to_vec()),
            Method::Hybrid => {
                let mut scores = vec![0.0_f32; self.candidates.len()];
                for signal in [&lexical_scores[..], neural] {
                    let mut rank = 1;
                    let mut previous = None;
                    for (position, index) in order(signal).into_iter().enumerate() {
                        if previous != Some(signal[index]) {
                            rank = position + 1;
                            previous = Some(signal[index]);
                        }
                        scores[index] += 1.0 / (60 + rank) as f32;
                    }
                }
                (order(&scores), scores)
            }
        };
        let mut selected = self
            .mandatory
            .iter()
            .map(|&row| (row, DisplayRow::structural("mandatory")))
            .collect::<BTreeMap<_, _>>();
        if estimate_text(family, &self.body(&selected, 0)) > budget {
            return None;
        }
        let omitted_ranks: BTreeMap<_, _> = order
            .iter()
            .take(self.shown_limit)
            .enumerate()
            .filter(|(_, index)| scores[**index] > 0.0)
            .map(|(position, &index)| {
                let candidate = &self.candidates[index];
                (candidate.row, (position + 1, candidate.file_line))
            })
            .collect();
        let label = if matches!(mode, Method::Lexical) {
            "lexical"
        } else {
            "neural"
        };
        let costs: Vec<_> = (0..self.lines.len())
            .map(|row| estimate_text(family, self.line(row)))
            .collect();
        let candidate_costs: Vec<usize> = self
            .candidates
            .iter()
            .map(|candidate| costs[candidate.row..candidate.end].iter().sum())
            .collect();
        let mut kept = 0;
        let mut coverage = 0;
        let mut groups = BTreeSet::new();
        let mut unique = BTreeSet::<(Option<usize>, &str)>::new();
        let mut shown_file_lines = BTreeSet::<(usize, usize)>::new();
        let mut remaining: Vec<_> = order
            .into_iter()
            .enumerate()
            .filter(|&(_, index)| {
                let candidate = &self.candidates[index];
                candidate_costs[index] <= budget
                    && self.lines[candidate.row..candidate.end]
                        .iter()
                        .all(|line| line.len() <= MAX_SHOWN_ROW_BYTES)
            })
            .collect();
        while kept < self.shown_limit && !remaining.is_empty() {
            let utility = |(position, index): (usize, usize)| {
                if kept == 0 {
                    return -(position as f32);
                }
                let candidate = &self.candidates[index];
                let header_cost: usize = candidate
                    .headers
                    .iter()
                    .filter(|row| !selected.contains_key(row))
                    .map(|&row| costs[row])
                    .sum();
                let marginal_cost = candidate_costs[index] + header_cost;
                let uncovered = lexical
                    .get(index)
                    .map_or(0, |&(_, terms)| (terms & !coverage).count_ones());
                let new_group = candidate
                    .diversity_group
                    .is_some_and(|group| !groups.contains(&group));
                let same_file_neighbor = candidate
                    .diversity_group
                    .zip(candidate.file_line)
                    .is_some_and(|(group, line)| {
                        shown_file_lines
                            .range(
                                (group, line.saturating_sub(2))..=(group, line.saturating_add(2)),
                            )
                            .next()
                            .is_some()
                    });
                let base = 1.0 / (1.0 + position as f32 / 12.0);
                base * (1.0
                    + 0.05 * uncovered.min(4) as f32
                    + if new_group { 0.06 } else { 0.0 }
                    + if same_file_neighbor { 0.03 } else { 0.0 })
                    / (1.0 + marginal_cost.min(600) as f32 / 1500.0)
            };
            let (next, _) = remaining
                .iter()
                .copied()
                .enumerate()
                .map(|(next, entry)| (next, utility(entry)))
                .max_by(|(a, a_score), (b, b_score)| a_score.total_cmp(b_score).then(b.cmp(a)))?;
            let (position, index) = remaining.remove(next);
            let candidate = &self.candidates[index];
            let identity = (
                candidate
                    .headers
                    .last()
                    .copied()
                    .or(candidate.diversity_group),
                self.line(candidate.row)[candidate.content_offset..].trim(),
            );
            if unique.contains(&identity) {
                continue;
            }
            let mut trial = selected.clone();
            for &header in &candidate.headers {
                trial
                    .entry(header)
                    .or_insert(DisplayRow::structural("header"));
            }
            let reason = if matches!(mode, Method::Lexical)
                && !goal.is_empty()
                && candidate.item.contains(goal)
            {
                "exact"
            } else {
                label
            };
            trial.insert(
                candidate.row,
                DisplayRow {
                    reason,
                    rank: Some(position + 1),
                    file_line: candidate.file_line,
                },
            );
            for row in candidate.row + 1..candidate.end {
                trial.insert(row, DisplayRow::structural("neighbor"));
            }
            if estimate_text(family, &self.body(&trial, kept + 1)) <= budget {
                selected = trial;
                unique.insert(identity);
                groups.extend(candidate.diversity_group);
                shown_file_lines.extend(candidate.diversity_group.zip(candidate.file_line));
                coverage |= lexical.get(index).map_or(0, |&(_, terms)| terms);
                kept += 1;
            }
        }
        if kept == 0 {
            return None;
        }
        let body = self.body(&selected, kept);
        let mut spans = Vec::<Span>::new();
        let mut shown = 1 + self
            .status
            .as_deref()
            .map_or(0, |status| status.lines().count());
        for (row, _) in self.lines.iter().enumerate() {
            let (reason, rank, file_line, display) = if let Some(display) = selected.get(&row) {
                shown += 1;
                (
                    display.reason,
                    display.rank,
                    display.file_line,
                    Some((shown, shown)),
                )
            } else if let Some(&(rank, file_line)) = omitted_ranks.get(&row) {
                ("high_rank_omitted", Some(rank), file_line, None)
            } else {
                ("omitted", None, None, None)
            };
            if let Some(last) = spans.last_mut()
                && rank.is_none()
                && last.rank.is_none()
                && file_line.is_none()
                && last.file_line.is_none()
                && last.reason == reason
                && matches!((last.shown, display), (None, None) | (Some(_), Some(_)))
            {
                last.last = row + 1;
                if let (Some((first, _)), Some((_, end))) = (last.shown, display) {
                    last.shown = Some((first, end));
                }
            } else {
                spans.push(Span {
                    first: row + 1,
                    last: row + 1,
                    file_line,
                    shown: display,
                    reason,
                    rank,
                });
            }
        }
        let incomplete = self.source_incomplete
            || self.total_candidates > self.candidates.len()
            || spans.len() > MAX_SPANS;
        if spans.len() > MAX_SPANS {
            spans.retain(|span| span.shown.is_some() || span.rank.is_some());
            spans.truncate(MAX_SPANS);
        }
        Some(Rendered {
            body,
            spans,
            incomplete,
            candidates: self.candidates.len(),
        })
    }

    fn body(&self, selected: &BTreeMap<usize, DisplayRow>, kept: usize) -> String {
        let mut result = format!(
            "[Context selection: showing {kept} of {} {}. {} original output lines omitted{}{}.]",
            self.total_candidates,
            self.label,
            self.lines.len() - selected.len(),
            if self.total_candidates > self.candidates.len() {
                "; candidate pool capped"
            } else {
                ""
            },
            if self.source_incomplete {
                "; source coverage may be incomplete"
            } else {
                ""
            },
        );
        if let Some(status) = &self.status {
            result.push('\n');
            result.push_str(status);
        }
        for &row in selected.keys() {
            result.push('\n');
            result.push_str(self.line(row));
        }
        result
    }
}

#[cfg(test)]
mod tests;
