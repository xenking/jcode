use super::{Candidate, MAX_CANDIDATES, Pool};
use std::collections::{BTreeMap, HashMap};

impl Pool<'_> {
    pub(super) fn score_exact_matches(&mut self) {
        let mut query = BTreeMap::new();
        for token in tokens(self.goal) {
            let next = query.len();
            query.entry(token).or_insert(next);
        }
        if query.is_empty() {
            return;
        }

        let mut frequency = vec![0; query.len()];
        let mut hits = Vec::new();
        let mut headers = HashMap::new();
        for candidate in &self.candidates {
            self.exact_hits(candidate, &query, &mut headers, &mut hits);
            for &index in &hits {
                frequency[index] += 1;
            }
        }
        let mut weights = vec![0.0; query.len()];
        for (term, index) in &query {
            let weight = if term.contains(['_', '-', '.', ':', '/', '\\'])
                || term.chars().any(char::is_numeric)
                || term.chars().skip(1).any(char::is_uppercase)
            {
                5.0
            } else {
                1.0
            };
            let df = frequency[*index] as f32;
            weights[*index] =
                weight * ((self.candidates.len() as f32 - df + 0.5) / (df + 0.5)).ln_1p();
        }
        for index in 0..self.candidates.len() {
            self.exact_hits(&self.candidates[index], &query, &mut headers, &mut hits);
            self.candidates[index].exact_priority = hits.iter().map(|&hit| weights[hit]).sum();
        }
    }

    fn exact_hits(
        &self,
        candidate: &Candidate,
        query: &BTreeMap<&str, usize>,
        header_hits: &mut HashMap<usize, Vec<usize>>,
        hits: &mut Vec<usize>,
    ) {
        hits.clear();
        let prefix = &self.line(candidate.row)[..candidate.content_offset];
        if let Some((path, _)) = prefix
            .strip_suffix(':')
            .and_then(|prefix| prefix.rsplit_once(':'))
        {
            append_matches(path, query, hits);
        }
        for &header in &candidate.headers {
            let matches = header_hits.entry(header).or_insert_with(|| {
                let mut matches = Vec::new();
                let text = self.line(header);
                if Some(header) == candidate.file {
                    append_matches(text, query, &mut matches);
                } else if let Some(symbol) = text.strip_prefix("    - ") {
                    let name = symbol.split_once(" @ ").map_or(symbol, |(name, _)| name);
                    append_matches(name, query, &mut matches);
                }
                matches.sort_unstable();
                matches.dedup();
                matches
            });
            hits.extend(matches.iter());
        }
        let start = self.lines[candidate.row].start + candidate.content_offset;
        let end = self.lines[candidate.end - 1].end;
        append_matches(&self.text[start..end], query, hits);
        hits.sort_unstable();
        hits.dedup();
    }

    pub(super) fn cap_candidates(&mut self) {
        let count = self.candidates.len();
        if count <= MAX_CANDIDATES {
            return;
        }

        let mut selected = vec![false; count];
        selected[0] = true;
        selected[count - 1] = true;
        let mut ranked: Vec<_> = (1..count - 1)
            .filter(|&index| self.candidates[index].exact_priority > 0.0)
            .collect();
        let exact_slots = MAX_CANDIDATES / 2;
        if ranked.len() > exact_slots {
            ranked.select_nth_unstable_by(exact_slots, |&a, &b| {
                self.candidates[b]
                    .exact_priority
                    .total_cmp(&self.candidates[a].exact_priority)
                    .then(a.cmp(&b))
            });
            ranked.truncate(exact_slots);
        }
        for &index in &ranked {
            selected[index] = true;
        }

        let available = count - ranked.len() - 2;
        let slots = MAX_CANDIDATES - ranked.len() - 2;
        let mut remaining = 0;
        let mut sampled = 0;
        let mut next = available / (slots + 1);
        for keep in &mut selected {
            if !*keep {
                if remaining == next {
                    *keep = true;
                    sampled += 1;
                    next = (sampled + 1) * available / (slots + 1);
                }
                remaining += 1;
            }
        }
        let mut selected = selected.into_iter();
        self.candidates.retain(|_| selected.next().unwrap_or(false));
    }
}

fn append_matches(text: &str, query: &BTreeMap<&str, usize>, hits: &mut Vec<usize>) {
    for token in tokens(text) {
        hits.extend(query.get(token));
        if let Some((_, tail)) = token.rsplit_once(['/', '\\']) {
            hits.extend(query.get(tail));
        }
        if let Some((_, symbol)) = token.rsplit_once("::") {
            hits.extend(query.get(symbol));
        }
    }
}

fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch: char| {
        !ch.is_alphanumeric() && !matches!(ch, '_' | '-' | '.' | ':' | '/' | '\\')
    })
    .map(|word| word.trim_matches(['-', '.', ':', '/', '\\']))
    .filter(|word| !word.is_empty())
}
