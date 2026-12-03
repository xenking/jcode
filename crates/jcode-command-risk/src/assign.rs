//! How a shell word reads as an assignment, and what counts as a variable name.
//!
//! The variable layer, the definition scan and the assessor must agree on this
//! reading, so it lives in one place rather than in each of them.

use super::Token;

/// `NAME=value` or `NAME+=value`, returning the bare name and the value.
/// `--opt=value` and `dd of=...` are options and operands, not assignments.
pub(crate) fn split_assignment(text: &str) -> Option<(&str, &str)> {
    let (name, value) = text.split_once('=')?;
    let name = name.strip_suffix('+').unwrap_or(name);
    is_identifier(name).then_some((name, value))
}

pub(crate) fn is_assignment_word(text: &str) -> bool {
    split_assignment(text).is_some()
}

/// Exposed so the assessor can skip `X=1 rm -rf ...` prefixes and see `rm`.
pub(crate) fn starts_with_assignment(tokens: &[Token]) -> bool {
    tokens
        .first()
        .is_some_and(|token| is_assignment_word(&token.text))
}

/// The name an assignment word or declaration operand names (`A=1`, `A+=1`,
/// `A[0]=1`).
pub(crate) fn assigned_name(text: &str) -> String {
    text.split(['=', '+', '['])
        .next()
        .unwrap_or_default()
        .to_owned()
}

pub(crate) fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}
