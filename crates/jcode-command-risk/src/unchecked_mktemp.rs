//! `V=$(mktemp -d)` without `|| exit` leaves `V` empty when `mktemp` fails.
//!
//! A bare operand stays empty, but a path built around the variable can still
//! name a file on failure. Do not grant that path the temporary path's verdict.

use super::{
    CONDITIONALLY_DESTRUCTIVE, DESTRUCTIVE_COMMANDS, RiskFinding, RiskLevel, Token,
    vars::{Unchecked, VarEnv},
};

pub(super) fn finding(tokens: &[Token], words: &[Token], env: &VarEnv) -> Option<RiskFinding> {
    let has = |name: &str| words.iter().any(|word| word.basename() == name);
    let find_delete = || has("find") && words.iter().any(|word| word.text == "-delete");
    let mutates = || {
        words
            .iter()
            .any(|word| DESTRUCTIVE_COMMANDS.contains(&word.basename().as_str()))
            || find_delete()
            || ["mv", "cp", "tee"].into_iter().any(has)
            || CONDITIONALLY_DESTRUCTIVE.iter().any(|(name, flags)| {
                has(name) && words.iter().any(|word| flags.contains(&word.text.as_str()))
            })
    };
    let mut mutation = None;
    tokens
        .iter()
        .filter(|word| !word.is_operator && !word.literal_dollar)
        .find_map(|word| {
            let (name, taint) = env.unchecked_reference(&word.text)?;
            let writes = if word.is_redirect_target {
                word.is_truncating_redirect_target || word.appends
            } else {
                *mutation.get_or_insert_with(mutates)
            };
            if !writes {
                return None;
            }
            let text = word.text.as_str();
            let bare = text == format!("${name}") || text == format!("${{{name}}}") || text == "~";
            // Unquoted empty words disappear. `find -delete` can default to `.`.
            (taint == Unchecked::Derived || !bare || (word.unquoted_dollar && find_delete())).then(
                || RiskFinding {
                    level: RiskLevel::Confirm,
                    reason: format!(
                        "`{text}` may modify a path outside the temporary directory if the \
                     unchecked `mktemp` for `${name}` fails; add `|| exit 1` after the \
                     mktemp assignment"
                    ),
                    target: Some(text.to_owned()),
                },
            )
        })
}
