//! Shell word expansions whose result is known without running anything.
//!
//! These cover the forms agents write around paths: the shell's process ID
//! (`/tmp/out.$$`), a timestamp (`log-$(date +%s)`), and parameter operators
//! that trim a known value (`${repo##*/}`, `${case//\//-}`). Each returns a
//! stand-in value with the same shape as the real one. A timestamp or PID never
//! contains `/`, so it cannot move a path out of its directory.

/// `$$`, `$PPID`, `$BASHPID` and `$RANDOM` expand to a run of digits.
pub(crate) fn special_parameter(tail: &str) -> Option<(String, usize)> {
    if tail.starts_with("$$") {
        return Some(("12345".into(), 2));
    }
    ["PPID", "BASHPID", "RANDOM"].iter().find_map(|name| {
        let rest = tail.strip_prefix('$')?;
        let braced = format!("{{{name}}}");
        if rest.starts_with(&braced) {
            return Some(("12345".into(), braced.len() + 1));
        }
        let after = rest.strip_prefix(name)?;
        (!after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
            .then(|| ("12345".into(), name.len() + 1))
    })
}

/// `$(date [-u] +FORMAT)` where FORMAT prints only digits, letters, `-`, `_`,
/// `.`, `:` and `T`. Returns a stand-in timestamp of the same shape.
pub(crate) fn date_substitution(tail: &str) -> Option<(String, usize)> {
    let body_end = tail.find(')')?;
    let body = tail.strip_prefix("$(")?.get(..body_end - 2)?;
    let mut words = body.split_whitespace();
    if words.next()? != "date" {
        return None;
    }
    let mut format = None;
    for word in words {
        match word {
            "-u" | "--utc" if format.is_none() => {}
            _ if format.is_none() => {
                format = Some(word.trim_matches(['\'', '"']).strip_prefix('+')?)
            }
            _ => return None,
        }
    }
    let format = format?;
    let mut out = String::new();
    let mut chars = format.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next()? {
                'Y' | 'G' => out.push_str("2026"),
                'm' | 'd' | 'H' | 'M' | 'S' | 'y' | 'g' | 'I' | 'U' | 'V' | 'W' | 'u' | 'w' => {
                    out.push_str("01")
                }
                'j' => out.push_str("001"),
                's' => out.push_str("1796312585"),
                'N' => out.push_str("000000000"),
                'F' => out.push_str("2026-01-01"),
                'T' => out.push_str("01:01:01"),
                'Z' => out.push_str("UTC"),
                'z' => out.push_str("+0000"),
                '%' => out.push('%'),
                _ => return None,
            }
        } else if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':') {
            out.push(c);
        } else {
            return None;
        }
    }
    (!out.is_empty()).then_some((out, body_end + 1))
}

/// Apply a trimming or replacing parameter operator to every known value.
/// Supported: `#P`, `##P`, `%P`, `%%P` where P is literal text with at most a
/// leading (`#`) or trailing (`%`) `*`, and `//OLD/NEW` with literal text.
pub(crate) fn apply_operator(values: &[String], operator: &str) -> Option<Vec<String>> {
    // An unresolved value must stay unresolved, never be trimmed into a word.
    if values.iter().any(|value| value.contains(['$', '`'])) {
        return None;
    }
    values
        .iter()
        .map(|value| apply_one(value, operator))
        .collect()
}

fn apply_one(value: &str, operator: &str) -> Option<String> {
    if let Some(rest) = operator.strip_prefix("//") {
        let rest = rest.replace("\\/", "\u{0}");
        // The tokenizer drops the backslash of `${v//\//-}`, leaving `${v////-}`.
        let (old, new) = match rest.strip_prefix("//") {
            Some(new) => ("/", new),
            None => rest.split_once('/').unwrap_or((rest.as_str(), "")),
        };
        let (old, new) = (old.replace('\u{0}', "/"), new.replace('\u{0}', "/"));
        if old.is_empty() || !is_literal(&old) || !is_literal(&new) {
            return None;
        }
        return Some(value.replace(&old, &new));
    }
    let (longest, pattern, prefix) = if let Some(p) = operator.strip_prefix("##") {
        (true, p, true)
    } else if let Some(p) = operator.strip_prefix('#') {
        (false, p, true)
    } else if let Some(p) = operator.strip_prefix("%%") {
        (true, p, false)
    } else {
        (false, operator.strip_prefix('%')?, false)
    };
    let (wild, literal) = if prefix {
        match pattern.strip_prefix('*') {
            Some(literal) => (true, literal),
            None => (false, pattern),
        }
    } else {
        match pattern.strip_suffix('*') {
            Some(literal) => (true, literal),
            None => (false, pattern),
        }
    };
    if literal.is_empty() || !is_literal(literal) {
        return None;
    }
    Some(match (prefix, wild) {
        (true, false) => value.strip_prefix(literal).unwrap_or(value).to_owned(),
        (false, false) => value.strip_suffix(literal).unwrap_or(value).to_owned(),
        (true, true) => {
            let found = if longest {
                value.rfind(literal)
            } else {
                value.find(literal)
            };
            found
                .map_or(value, |index| &value[index + literal.len()..])
                .to_owned()
        }
        (false, true) => {
            let found = if longest {
                value.find(literal)
            } else {
                value.rfind(literal)
            };
            found.map_or(value, |index| &value[..index]).to_owned()
        }
    })
}

fn is_literal(text: &str) -> bool {
    !text.contains(['*', '?', '[', '$', '`', '\\', '{', '}'])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trimming_operators_follow_the_shell() {
        let v = |op: &str| apply_one("earendil-works/pi/x.tar.gz", op);
        assert_eq!(v("##*/").as_deref(), Some("x.tar.gz"));
        assert_eq!(v("#*/").as_deref(), Some("pi/x.tar.gz"));
        assert_eq!(v("%%/*").as_deref(), Some("earendil-works"));
        assert_eq!(v("%/*").as_deref(), Some("earendil-works/pi"));
        assert_eq!(v("%.gz").as_deref(), Some("earendil-works/pi/x.tar"));
        assert_eq!(v("#earendil-").as_deref(), Some("works/pi/x.tar.gz"));
        assert_eq!(v("//\\//-").as_deref(), Some("earendil-works-pi-x.tar.gz"));
        assert_eq!(v("////-").as_deref(), Some("earendil-works-pi-x.tar.gz"));
        assert_eq!(v("#*[/]"), None);
        assert_eq!(v("/x/y"), None);
    }

    #[test]
    fn timestamps_and_process_ids_are_slash_free() {
        assert_eq!(
            date_substitution("$(date -u +%Y%m%dT%H%M%SZ)/x"),
            Some(("20260101T010101Z".into(), 26))
        );
        assert!(date_substitution("$(date +%D)").is_none());
        assert!(date_substitution("$(date -d yesterday +%s)").is_none());
        assert_eq!(special_parameter("$$.json"), Some(("12345".into(), 2)));
        assert_eq!(special_parameter("$RANDOM/x"), Some(("12345".into(), 7)));
        assert!(special_parameter("$RANDOMX").is_none());
    }
}
