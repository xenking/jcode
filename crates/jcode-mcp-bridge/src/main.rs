#![deny(unsafe_code)]

use clap::Parser;
use jcode_mcp_bridge::BridgeConfig;
use jcode_mcp_bridge::mcp::serve_stdio;
use jcode_mcp_bridge::tools::ToolEngine;
use jcode_mcp_bridge::transport::LocalJcodeConnector;
use std::path::PathBuf;
use std::sync::Arc;

/// Local stdio MCP server bridging MCP clients to the local Jcode harness runtime.
#[derive(Debug, Parser)]
#[command(name = "jcode-mcp-bridge", version)]
struct Cli {
    /// Allowed root directory for `working_dir` in `jcode_submit_task` (repeatable).
    /// Operational guardrail only — NOT an OS security sandbox.
    #[arg(long = "allowed-root")]
    allowed_roots: Vec<PathBuf>,

    /// Path to the `jcode` binary (defaults to `$HOME/.local/bin/jcode` if present, else `jcode`).
    /// Ignored when `JCODE_API_SOCKET` is explicitly set.
    #[arg(long = "jcode-bin")]
    jcode_bin: Option<PathBuf>,

    /// Path to the `0600` task-identity JSON file (defaults to `~/.jcode/antigravity-mcp-tasks.json`).
    #[arg(long = "state-file")]
    state_file: Option<PathBuf>,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let config = BridgeConfig::new(cli.allowed_roots, cli.jcode_bin, cli.state_file)?;
    let connector = Arc::new(LocalJcodeConnector::new(config.jcode_bin.clone()));
    let engine = Arc::new(ToolEngine::new(config, connector));
    serve_stdio(engine)
}
