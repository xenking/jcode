#[cfg(unix)]
use anyhow::Result;

/// Optional configuration may be absent, but invalid Unicode is diagnostic.
pub(super) fn optional_env(key: &str) -> Option<String> {
    match jcode_env::var(key) {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => {
            crate::logging::warn(&format!("Cannot read {key}: {error}"));
            None
        }
    }
}

#[cfg(unix)]
pub(super) fn validate_serverless_context_guard(required: bool, serverless: bool) -> Result<()> {
    anyhow::ensure!(
        !required || serverless,
        "--require-serverless-context requires --serverless and cannot use local inference"
    );
    Ok(())
}
