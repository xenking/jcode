/// Preserve unconditional behavior for older clients that omit a boolean.
pub(super) fn default_true() -> bool {
    true
}

pub(super) fn is_false(value: &bool) -> bool {
    !*value
}
