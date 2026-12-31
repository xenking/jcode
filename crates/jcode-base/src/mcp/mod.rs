//! MCP (Model Context Protocol) client implementation
//!
//! Connects to MCP servers via JSON-RPC over stdio, Streamable HTTP, or legacy
//! HTTP+SSE. Remote servers support static headers and explicit OAuth login.
//! Supports shared server pools so multiple sessions reuse the same
//! MCP server processes instead of spawning duplicates.

pub mod approvals;
pub mod budget;
mod client;
mod discovery;
pub mod failure_ledger;
mod manager;
pub mod oauth;
pub mod pool;
mod protocol;
mod remote;
pub mod schema_cache;
mod tool;

pub use client::{
    DEFAULT_MCP_REQUEST_TIMEOUT, McpClient, McpHandle, McpSkill, interactive_connect,
    request_timeout_for,
};
pub use manager::{McpAttachment, McpManager};
pub use pool::{SharedMcpPool, get_shared_pool, init_shared_pool};
pub use protocol::*;
pub use schema_cache::McpSchemaCache;
pub use tool::{
    McpTool, approval_request, create_mcp_tools, create_mcp_tools_from_cached,
    create_mcp_tools_from_cached_many, dispatch_name, dispatch_names, render_tool_result,
    take_accept_large_output,
};

// Hold this only across a local read/merge/atomic rename. Discovery and tool
// calls must never wait behind another server's subprocess handshake here.
fn writer_lock(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    file.lock()?;
    Ok(file)
}

#[cfg(test)]
#[path = "tests/startup.rs"]
mod startup_tests;
