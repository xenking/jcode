//! Shell word expansions whose value or shape is known without execution.
//!
//! PIDs and selected timestamp formats supply only a slash-free part of a name.
//! They do not supply a concrete path for filesystem checks.

// The dollar keeps literal-only consumers conservative. NUL cannot occur in
// executable shell source, so a user variable cannot be mistaken for a marker.
pub(crate) const RUNTIME_LEAF: &str = "$\0runtime_leaf";

/// `$(date [-u] +FORMAT)` where FORMAT prints only digits, letters, `-`, `_`,
/// `.`, `:`, `+` and `%`. Return the length of the substitution.
pub(crate) fn date_substitution(tail: &str) -> Option<usize> {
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
    let format = format.filter(|format| !format.is_empty())?;
    let mut chars = format.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            if !"YGmdHMSygIUVWuwjsNFTz%".contains(chars.next()?) {
                return None;
            }
        } else if !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '.' | ':') {
            return None;
        }
    }
    Some(body_end + 1)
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
    fn date_accepts_only_slash_free_formats() {
        let timestamp = "$(date -u +%Y%m%dT%H%M%SZ)";
        assert_eq!(date_substitution(timestamp), Some(timestamp.len()));
        assert!(date_substitution("$(date +%D)").is_none());
        assert!(date_substitution("$(date -d yesterday +%s)").is_none());
        assert!(date_substitution("$(date +%Z)").is_none());
    }
}
