#![deny(unsafe_code)]

pub mod mcp;
pub mod state;
pub mod tool_schemas;
pub mod tools;
pub mod transport;

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

/// Runtime configuration for the local MCP bridge.
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    /// Canonicalized roots permitted for `working_dir` in `jcode_submit_task`.
    /// Guardrail only — not an OS security sandbox.
    pub allowed_roots: Vec<PathBuf>,
    /// Path to the `jcode` executable used when `JCODE_API_SOCKET` is unset.
    pub jcode_bin: PathBuf,
    /// Path to the `0600` task-identity JSON file.
    pub state_file: PathBuf,
}

impl BridgeConfig {
    /// Canonicalize configured `--allowed-root` entries at startup so containment
    /// checks fail fast if a configured root does not exist or is not a directory.
    pub fn new(
        allowed_roots: Vec<PathBuf>,
        jcode_bin: Option<PathBuf>,
        state_file: Option<PathBuf>,
    ) -> Result<Self> {
        let mut canonical_roots = Vec::with_capacity(allowed_roots.len());
        for root in allowed_roots {
            let canon = std::fs::canonicalize(&root).with_context(|| {
                format!("failed to canonicalize --allowed-root {}", root.display())
            })?;
            if !canon.is_dir() {
                bail!("--allowed-root is not a directory: {}", canon.display());
            }
            canonical_roots.push(canon);
        }

        let jcode_bin = jcode_bin.unwrap_or_else(default_jcode_bin);
        let state_file = state_file.unwrap_or_else(default_state_file);

        Ok(Self {
            allowed_roots: canonical_roots,
            jcode_bin,
            state_file,
        })
    }

    /// Canonicalize and validate a requested `working_dir` against `--allowed-root`.
    pub fn validate_working_dir(&self, working_dir: &str) -> Result<PathBuf> {
        let trimmed = working_dir.trim();
        if trimmed.is_empty() {
            bail!("working_dir must not be empty");
        }
        let canon = std::fs::canonicalize(trimmed).with_context(|| {
            format!("working_dir does not exist or cannot be resolved: {trimmed}")
        })?;
        if !canon.is_dir() {
            bail!("working_dir is not a directory: {}", canon.display());
        }
        if !self.allowed_roots.is_empty()
            && !self
                .allowed_roots
                .iter()
                .any(|root| canon.starts_with(root))
        {
            let roots = self
                .allowed_roots
                .iter()
                .map(|r| r.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "working_dir '{}' (resolved to '{}') is outside --allowed-root [{}]",
                trimmed,
                canon.display(),
                roots
            );
        }
        Ok(canon)
    }
}

pub fn default_jcode_bin() -> PathBuf {
    if let Some(home) = jcode_env::var_os("HOME") {
        let candidate = Path::new(&home).join(".local/bin/jcode");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("jcode")
}

pub fn default_state_file() -> PathBuf {
    jcode_sdk::user_jcode_home().join("antigravity-mcp-tasks.json")
}
