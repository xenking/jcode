use super::*;

impl JcodeClient {
    /// Configure the tools available to a session before starting a turn.
    ///
    /// Custom tool invocations arrive as [`ApiEvent::ToolCall`] on [`Self::events`].
    /// Subscribe before sending a message and answer each invocation with
    /// [`Self::submit_tool_result`]. The SDK does not execute custom tools itself.
    pub fn configure_tools(&self, session_id: &str, tools: ToolConfiguration) -> Result<()> {
        match self
            .request_ok(ApiRequest::ConfigureTools {
                session_id: session_id.to_string(),
                tools,
            })?
            .event
        {
            ApiEvent::Ok => Ok(()),
            other => Err(unexpected("ok", &other)),
        }
    }

    /// Inspect servers for a verified local attachment. The caller must
    /// explicitly select a listed revision before contacting a server.
    pub fn project_mcp(
        &self,
        session_id: &str,
        action: jcode_harness_api::project_mcp::Action,
    ) -> Result<jcode_harness_api::project_mcp::Catalog> {
        if !self.supports(jcode_harness_api::project_mcp::CAPABILITY) {
            return Err(Error::new(
                ErrorKind::UnsupportedCapability,
                "Project server controls unavailable",
            ));
        }
        match self
            .request_ok(ApiRequest::ProjectMcp {
                session_id: session_id.into(),
                action,
            })?
            .event
        {
            ApiEvent::ProjectMcp {
                session_id: id,
                catalog,
            } if id == session_id => Ok(catalog),
            _ => Err(Error::new(
                ErrorKind::UnexpectedReply,
                "Invalid project server reply",
            )),
        }
    }

    /// List the effective tool definitions available to a session.
    pub fn list_tools(&self, session_id: &str) -> Result<Vec<SessionToolDefinition>> {
        match self
            .request_ok(ApiRequest::ListTools {
                session_id: session_id.to_string(),
            })?
            .event
        {
            ApiEvent::Tools { tools, .. } => Ok(tools),
            other => Err(unexpected("tools", &other)),
        }
    }

    /// Complete a custom [`ApiEvent::ToolCall`] using its session and call ids.
    ///
    /// Pass textual output (serialize structured results as JSON) and `None`
    /// for success, or `Some(message)` to report a tool execution failure.
    pub fn submit_tool_result(
        &self,
        session_id: &str,
        call_id: &str,
        output: &str,
        error: Option<String>,
    ) -> Result<()> {
        match self
            .request_ok(ApiRequest::ToolResult {
                session_id: session_id.to_string(),
                call_id: call_id.to_string(),
                output: output.to_string(),
                error,
            })?
            .event
        {
            ApiEvent::Ok => Ok(()),
            other => Err(unexpected("ok", &other)),
        }
    }
}
