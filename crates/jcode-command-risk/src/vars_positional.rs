//! Positional parameters and the state a function call may change.

use super::{Token, UNKNOWN, VarEnv};

impl VarEnv {
    /// `set -- WORDS` assigns `$1`..`$9`. Words that split at runtime must
    /// split the same way in every variant, or the positions stay unknown.
    pub(super) fn set_positional(&mut self, words: &[Token], definite: bool) {
        let mut positions: Vec<Vec<String>> = Vec::new();
        for word in words {
            let Some(values) = definite
                .then(|| self.resolve_word(&word.text))
                .flatten()
                .filter(|values| values.iter().all(|value| !value.contains('$')))
            else {
                return self.forget_positional();
            };
            let fields: Vec<Vec<&str>> = values
                .iter()
                .map(|value| {
                    if word.unquoted_dollar {
                        value.split_whitespace().collect()
                    } else {
                        vec![value.as_str()]
                    }
                })
                .collect();
            let width = fields.first().map_or(0, Vec::len);
            if fields.iter().any(|split| split.len() != width) {
                return self.forget_positional();
            }
            for index in 0..width {
                let mut column: Vec<String> =
                    fields.iter().map(|split| split[index].to_owned()).collect();
                column.dedup();
                positions.push(column);
            }
        }
        for index in 1..=9 {
            let value = positions
                .get(index - 1)
                .cloned()
                .unwrap_or_else(|| vec![String::new()]);
            self.set(&index.to_string(), value);
        }
    }

    pub(super) fn forget_positional(&mut self) {
        for index in 1..=9 {
            self.set(&index.to_string(), vec![UNKNOWN.into()]);
        }
    }

    /// Bind `$1`..`$9` for a function body to the arguments of its calls.
    pub(crate) fn bind_positional(&mut self, arguments: &[Vec<String>]) {
        for index in 1..=9 {
            let value = arguments
                .get(index - 1)
                .cloned()
                .unwrap_or_else(|| vec![UNKNOWN.into()]);
            self.set(&index.to_string(), value);
        }
    }

    pub(super) fn shift_positional(&mut self, count: usize) {
        for index in 1..=9 {
            let value = self
                .values
                .get(&(index + count).to_string())
                .cloned()
                .unwrap_or_else(|| vec![UNKNOWN.into()]);
            self.set(&index.to_string(), value);
        }
    }

    /// Names whose value differs from `before`, for a function body that may
    /// run at each call.
    pub(crate) fn changed_since(&self, before: &Self) -> Vec<String> {
        self.values
            .iter()
            .filter(|(name, value)| before.values.get(*name) != Some(value))
            .map(|(name, _)| name.clone())
            .chain(
                self.unchecked
                    .keys()
                    .filter(|name| !before.unchecked.contains_key(*name))
                    .cloned(),
            )
            .collect()
    }

    /// A call to a function whose body assigns `names`.
    pub(crate) fn forget(&mut self, names: &[String]) {
        for name in names {
            self.set(name, vec![UNKNOWN.into()]);
        }
    }

    /// A function now answers to `name`, so the gate stops trusting what the
    /// command of that name would print (`mktemp`, `pwd`, `date`).
    pub(crate) fn shadow(&mut self, name: &str) {
        self.shadowed.insert(name.to_owned());
    }

    pub(crate) fn is_shadowed(&self, name: &str) -> bool {
        self.shadowed.contains(name)
    }
}
