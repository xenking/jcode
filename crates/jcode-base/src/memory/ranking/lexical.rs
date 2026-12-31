use std::collections::BTreeMap;

pub fn lexical_scores(goal: &str, items: &[&str]) -> Vec<f32> {
    lexical_evidence(goal, items)
        .into_iter()
        .map(|(score, _)| score)
        .collect()
}

/// The low 64 bits identify query terms present in each candidate. Terms beyond
/// this coverage limit still contribute to BM25.
pub fn lexical_evidence(goal: &str, items: &[&str]) -> Vec<(f32, u64)> {
    const K1: f32 = 1.2;
    const B: f32 = 0.75;

    let query = terms(goal);
    if query.is_empty() {
        return vec![(0.0, 0); items.len()];
    }
    let docs: Vec<_> = items.iter().map(|item| terms(item)).collect();
    let n = docs.len().max(1) as f32;
    let avgdl = (docs.iter().map(BTreeMap::len).sum::<usize>() as f32 / n).max(1.0);
    let idf: Vec<_> = query
        .into_iter()
        .filter_map(|(term, (weight, _))| {
            let df = docs.iter().filter(|doc| doc.contains_key(&term)).count() as f32;
            (df > 0.0).then_some((term, weight * ((n - df + 0.5) / (df + 0.5)).ln_1p()))
        })
        .collect();

    docs.iter()
        .map(|doc| {
            let norm = K1 * (1.0 - B + B * doc.len() as f32 / avgdl);
            let mut coverage = 0;
            let score = idf
                .iter()
                .enumerate()
                .filter_map(|(index, (term, idf))| {
                    let (_, frequency) = doc.get(term)?;
                    coverage |= 1_u64.checked_shl(index as u32).unwrap_or(0);
                    let f = *frequency as f32;
                    Some(idf * f * (K1 + 1.0) / (f + norm))
                })
                .sum();
            (score, coverage)
        })
        .collect()
}

fn terms(text: &str) -> BTreeMap<String, (f32, usize)> {
    let mut terms = BTreeMap::<String, (f32, usize)>::new();
    let mut add = |term: String, weight: f32| {
        let entry = terms.entry(term).or_default();
        entry.0 = entry.0.max(weight);
        entry.1 += 1;
    };

    for raw in text
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-' | '.' | ':' | '/' | '\\'))
    {
        let raw = raw.trim_matches(['-', '.', ':', '/', '\\']);
        if raw.is_empty() {
            continue;
        }
        let identifier = raw.contains(['_', '-', '.', ':', '/', '\\'])
            || raw.chars().any(char::is_uppercase)
            || raw.chars().any(char::is_numeric);
        if identifier || raw.chars().count() >= 2 {
            add(format!("={raw}"), if identifier { 5.0 } else { 2.0 });
        }
        for word in raw.split(['_', '-', '.', ':', '/', '\\']) {
            let mut start = 0;
            let mut previous: Option<char> = None;
            let mut chars = word.char_indices().peekable();
            while let Some((offset, ch)) = chars.next() {
                if previous.is_some_and(|prev| {
                    ch.is_uppercase()
                        && (prev.is_lowercase()
                            || prev.is_uppercase()
                                && chars.peek().is_some_and(|(_, next)| next.is_lowercase()))
                }) {
                    add_word(&word[start..offset], &mut add);
                    start = offset;
                }
                previous = Some(ch);
            }
            add_word(&word[start..], &mut add);
        }
    }
    terms
}

fn add_word(word: &str, add: &mut impl FnMut(String, f32)) {
    if word.chars().count() < 2 {
        return;
    }
    let lower = word.to_lowercase();
    for (stem, english) in [
        ("\u{043f}\u{043e}\u{0442}\u{0435}\u{0440}", "loss"),
        ("\u{043f}\u{043e}\u{0442}\u{0435}\u{0440}", "lost"),
        ("\u{0443}\u{0442}\u{0440}\u{0430}\u{0442}", "loss"),
        ("\u{0430}\u{0440}\u{0435}\u{043d}\u{0434}", "lease"),
        (
            "\u{043e}\u{0431}\u{0440}\u{0430}\u{0431}\u{043e}\u{0442}",
            "handler",
        ),
        (
            "\u{043e}\u{0431}\u{0440}\u{0430}\u{0431}\u{043e}\u{0442}",
            "handle",
        ),
        ("\u{043e}\u{0448}\u{0438}\u{0431}", "error"),
        ("\u{043e}\u{0442}\u{043c}\u{0435}\u{043d}", "cancel"),
        ("\u{043e}\u{0436}\u{0438}\u{0434}\u{0430}", "wait"),
        (
            "\u{0431}\u{043b}\u{043e}\u{043a}\u{0438}\u{0440}\u{043e}\u{0432}",
            "lock",
        ),
        (
            "\u{0442}\u{0430}\u{0439}\u{043c}\u{0430}\u{0443}\u{0442}",
            "timeout",
        ),
        ("\u{043f}\u{043e}\u{0432}\u{0442}\u{043e}\u{0440}", "retry"),
        (
            "\u{0432}\u{043e}\u{0441}\u{0441}\u{0442}\u{0430}\u{043d}\u{043e}\u{0432}",
            "recover",
        ),
        ("\u{0441}\u{0431}\u{043e}", "fail"),
    ] {
        if lower.starts_with(stem) {
            add(english.to_owned(), 1.0);
        }
    }
    add(lower, 1.0);
}
