//! `V=$(mktemp -d)` without `|| exit` leaves `V` empty when `mktemp` fails.
//!
//! Most uses of such a variable stay harmless on failure: `rm -rf "$V"` gets an
//! empty operand, and a write to `"$V/app.log"` fails or leaves one stray file.
//! A recursive delete of `"$V/suffix"` is the exception, because it becomes a
//! delete of `/suffix`. Only that form is refused, and the refusal names the
//! one-line fix.

use super::{
    DESTRUCTIVE_COMMANDS, RiskFinding, RiskLevel, Token,
    vars::{Unchecked, VarEnv},
};

pub(super) fn finding(words: &[Token], env: &VarEnv) -> Option<RiskFinding> {
    let has = |name: &str| words.iter().any(|word| word.basename() == name);
    let deletes_recursively = (words
        .iter()
        .any(|word| DESTRUCTIVE_COMMANDS.contains(&word.basename().as_str()))
        && words.iter().any(Token::is_recursive_flag))
        || (has("find") && words.iter().any(|word| word.text == "-delete"));
    if !deletes_recursively {
        return None;
    }
    words
        .iter()
        .filter(|word| !word.is_flag() && !word.is_operator && !word.literal_dollar)
        .find_map(|word| {
            let (name, taint) = env.unchecked_reference(&word.text)?;
            let text = word.text.as_str();
            let bare = text == format!("${name}") || text == format!("${{{name}}}") || text == "~";
            (taint == Unchecked::Derived || !bare).then(|| RiskFinding {
                level: RiskLevel::Confirm,
                reason: format!(
                    "`{text}` deletes recursively below `${name}`, which is empty if its \
                     `mktemp` fails, so the delete would start at `/`; add `|| exit 1` after \
                     the mktemp assignment"
                ),
                target: Some(text.to_owned()),
            })
        })
}
