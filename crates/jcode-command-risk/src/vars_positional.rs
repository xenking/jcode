//! Positional parameters and the state a function call may change.

use super::{ONE_BRANCH, Token, UNKNOWN, VarEnv};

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

    /// The values `name` may hold, when it was assigned in this command.
    pub(crate) fn value(&self, name: &str) -> Option<&Vec<String>> {
        self.values.get(name)
    }

    /// A trap set inside a branch exists only where that branch ran, so a
    /// variable assigned only on that branch holds what the branch assigned.
    pub(crate) fn settle_branches(&mut self, set_with: &Self) {
        for (name, value) in &mut self.values {
            if value.len() > 1
                && value.iter().any(|v| v == ONE_BRANCH)
                && set_with
                    .values
                    .get(name)
                    .is_some_and(|known| known.iter().all(|v| v != ONE_BRANCH))
            {
                value.retain(|v| v != ONE_BRANCH);
            }
        }
    }

    /// After a call, `$1`..`$9` are the caller's again, and a variable the
    /// body declared local has the caller's value unless the declaration did
    /// not run, so it may hold either.
    pub(crate) fn return_to(&mut self, caller: &Self, locals: &[String]) {
        for index in 1..=9 {
            let name = index.to_string();
            match caller.values.get(&name) {
                Some(value) => self.set(&name, value.clone()),
                None => {
                    self.values.remove(&name);
                }
            }
        }
        for name in locals {
            let mut before = caller.clone();
            before.values.retain(|key, _| key == name);
            let mut after = self.clone();
            after.values.retain(|key, _| key == name);
            before.join(after);
            match before.values.remove(name) {
                Some(value) => self.set(name, value),
                None => {
                    self.values.remove(name);
                }
            }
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
