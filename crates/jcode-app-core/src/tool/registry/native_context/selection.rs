use super::{TokenFamily, ToolOutput, Value, decimal, estimate_text};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

const MAX_CANDIDATES: usize = 1024;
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

struct Candidate {
    row: usize,
    file_line: Option<usize>,
    file: Option<usize>,
    headers: Vec<usize>,
    item: String,
}

pub(in crate::tool::registry) struct Pool<'a> {
    text: std::borrow::Cow<'a, str>,
    lines: Vec<Range<usize>>,
    candidates: Vec<Candidate>,
    mandatory: Vec<usize>,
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
        _stock_body: &str,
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
            source_incomplete: false,
            total_candidates: 0,
            shown_limit: 6,
            label: "rendered match lines",
        };
        match name {
            "agentgrep" => pool.agentgrep(input)?,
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
            pool.source_incomplete = true;
        }
        for candidate in &mut pool.candidates {
            if let Some(file) = candidate.file {
                let path = &pool.text[pool.lines[file].clone()];
                if path.len() <= 512 {
                    candidate.item.push_str(path);
                    candidate.item.push('\n');
                }
            }
            candidate
                .item
                .push_str(&pool.text[pool.lines[candidate.row].clone()]);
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
            file_line,
            file,
            headers,
            item: String::new(),
        });
    }

    fn agentgrep(&mut self, input: &Value) -> Option<()> {
        if input.get("paths_only").and_then(Value::as_bool) == Some(true) {
            self.shown_limit = 8;
            self.label = "paths";
            for row in 0..self.lines.len() {
                let text = self.line(row);
                if text.is_empty() || text.starts_with(char::is_whitespace) {
                    return None;
                }
                self.push(row, None, None, Vec::new());
            }
            return Some(());
        }
        if input.get("mode").and_then(Value::as_str).unwrap_or("grep") != "grep"
            || self.lines.len() < 2
            || !self.line(0).starts_with("query: ")
        {
            return None;
        }
        let (matches, _) = self.line(1).strip_prefix("matches: ")?.split_once(" in ")?;
        let total_matches = matches.parse::<usize>().ok()?;
        self.mandatory.extend([0, 1]);
        let mut file = None;
        let mut symbols = None;
        let mut group = None;
        for row in 2..self.lines.len() {
            let line = self.line(row);
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("      - @ ") {
                let (number, _) = rest.split_once(' ')?;
                if !decimal(number) {
                    return None;
                }
                let number = number.parse::<usize>().ok().filter(|number| *number > 0)?;
                let file = file?;
                let mut headers = vec![file];
                headers.extend(symbols);
                headers.extend(group);
                self.source_incomplete |= line.contains(" [truncated: ");
                self.push(row, Some(number), Some(file), headers);
            } else if line.starts_with("    - ... ") || line.starts_with("... ") {
                let local = line.starts_with("    ");
                self.source_incomplete = true;
                self.mandatory.push(row);
                if local {
                    self.mandatory.push(file?);
                }
            } else if line.starts_with("    - other: ") {
                // Inventory of symbols outside the match groups.
            } else if line.starts_with("    - ") && file.is_some() {
                group = Some(row);
            } else if line.starts_with("  symbols: ") && file.is_some() && group.is_none() {
                symbols = Some(row);
            } else if !line.starts_with(char::is_whitespace) {
                file = Some(row);
                symbols = None;
                group = None;
            } else {
                return None;
            }
        }
        self.source_incomplete |= self.candidates.len() != total_matches;
        Some(())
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
            jcode_base::memory::lexical_scores(goal, &self.items())
        } else {
            Vec::new()
        };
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
            Method::Lexical => (order(&lexical), lexical),
            Method::Neural => (order(neural), neural.to_vec()),
            Method::Hybrid => {
                let mut scores = vec![0.0_f32; self.candidates.len()];
                for ranks in [order(&lexical), order(neural)] {
                    for (position, index) in ranks.into_iter().enumerate() {
                        scores[index] += 1.0 / (61 + position) as f32;
                    }
                }
                (order(&scores), scores)
            }
        };
        let mut selected = self
            .mandatory
            .iter()
            .map(|&row| (row, ("mandatory", None, None)))
            .collect::<BTreeMap<_, _>>();
        let mut omitted_ranks = BTreeMap::new();
        let mut unique = BTreeSet::new();
        let mut kept = 0;
        let label = if matches!(mode, Method::Lexical) {
            "lexical"
        } else {
            "neural"
        };
        for (position, &index) in order.iter().enumerate() {
            let candidate = &self.candidates[index];
            let rank = position + 1;
            if rank <= self.shown_limit && scores[index] > 0.0 {
                omitted_ranks.insert(candidate.row, (rank, candidate.file_line));
            }
            if kept >= self.shown_limit {
                break;
            }
            let identity = (
                candidate.file,
                candidate.file_line,
                self.line(candidate.row),
            );
            if unique.contains(&identity) {
                continue;
            }
            let mut trial = selected.clone();
            for &header in &candidate.headers {
                trial.entry(header).or_insert(("header", None, None));
            }
            let reason = if matches!(mode, Method::Lexical)
                && !goal.is_empty()
                && self.line(candidate.row).contains(goal)
            {
                "exact"
            } else {
                label
            };
            trial.insert(candidate.row, (reason, Some(rank), candidate.file_line));
            if estimate_text(family, &self.body(&trial, kept + 1)) <= budget {
                selected = trial;
                unique.insert(identity);
                kept += 1;
            }
        }
        if kept == 0 {
            return None;
        }
        let body = self.body(&selected, kept);
        let mut spans = Vec::<Span>::new();
        let mut shown = 1;
        for (row, _) in self.lines.iter().enumerate() {
            let (reason, rank, file_line, display) =
                if let Some(&(reason, rank, file_line)) = selected.get(&row) {
                    shown += 1;
                    (reason, rank, file_line, Some((shown, shown)))
                } else if let Some(&(rank, file_line)) = omitted_ranks.get(&row) {
                    ("high_rank_omitted", Some(rank), file_line, None)
                } else {
                    ("omitted", None, None, None)
                };
            if let Some(last) = spans.last_mut()
                && display.is_none()
                && last.shown.is_none()
                && rank.is_none()
                && last.rank.is_none()
                && last.reason == reason
            {
                last.last = row + 1;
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
        let incomplete = self.source_incomplete || spans.len() > MAX_SPANS;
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

    fn body(
        &self,
        selected: &BTreeMap<usize, (&'static str, Option<usize>, Option<usize>)>,
        kept: usize,
    ) -> String {
        let mut result = format!(
            "[Context selection: showing {kept} of {} {}. {} original output lines omitted{}.]",
            self.total_candidates,
            self.label,
            self.lines.len() - selected.len(),
            if self.source_incomplete {
                "; source coverage may be incomplete"
            } else {
                ""
            },
        );
        for &row in selected.keys() {
            result.push('\n');
            result.push_str(self.line(row));
        }
        result
    }
}

#[cfg(test)]
mod tests;
