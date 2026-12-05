use super::*;

#[async_trait]
impl Tool for SessionSearchTool {
    fn effect(&self, _input: &Value, _ctx: &ToolContext) -> jcode_tool_core::ToolEffect {
        jcode_tool_core::ToolEffect::HostRead
    }

    fn name(&self) -> &str {
        "session_search"
    }

    fn description(&self) -> &str {
        "Search past chat sessions by query, or read one current-session message by index."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "intent": crate::tool::intent_schema_property(),
                "query": {
                    "type": "string",
                    "description": "Distinctive keywords; stop-word-only queries are rejected."
                },
                "mode": {
                    "type": "string",
                    "enum": ["text", "images"],
                    "description": "List image metadata. Load an image with read using session-image://<image_id>."
                },
                "session_id": {
                    "type": "string",
                    "description": "In images mode, restrict to this exact Jcode session ID."
                },
                "message_index": {
                    "type": "integer",
                    "description": "Read this zero-based message from the current session, including tool content. Alternative to query."
                },
                "working_dir": {
                    "type": "string",
                    "description": "Working directory path prefix, case-insensitive."
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_LIMIT,
                    "description": "Max results."
                },
                "include_current": {
                    "type": "boolean",
                    "description": "Include this session. Default false."
                },
                "include_tools": {
                    "type": "boolean",
                    "description": "Include raw tool calls/results. Default false; tool intents and todo names are always searched."
                },
                "include_system": {
                    "type": "boolean",
                    "description": "Include system messages. Default false."
                },
                "max_per_session": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_MAX_PER_SESSION,
                    "description": "Hits per session. Default 1."
                },
                "role": {
                    "type": "string",
                    "enum": ["all", "user", "assistant", "metadata"],
                    "description": "Default all."
                },
                "provider": {
                    "type": "string",
                    "description": "Provider substring, e.g. openai."
                },
                "model": {
                    "type": "string",
                    "description": "Model substring."
                },
                "after": {
                    "type": "string",
                    "description": "At or after this RFC3339 time or YYYY-MM-DD date."
                },
                "before": {
                    "type": "string",
                    "description": "At or before; same formats as after."
                },
                "saved": {
                    "type": "boolean",
                    "description": "Filter Jcode sessions by saved flag."
                },
                "debug": {
                    "type": "boolean",
                    "description": "Filter by debug/test flag."
                },
                "canary": {
                    "type": "boolean",
                    "description": "Filter by canary flag."
                },
                "source": {
                    "type": "string",
                    "enum": ["all", "jcode", "claude", "codex", "pi", "opencode", "cursor"],
                    "description": "Default all."
                },
                "include_external": {
                    "type": "boolean",
                    "description": "Include non-Jcode sessions. Default true."
                },
                "context_before": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_CONTEXT_MESSAGES,
                    "description": "Messages shown before each hit."
                },
                "context_after": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_CONTEXT_MESSAGES,
                    "description": "Messages shown after each hit."
                },
                "max_scan_sessions": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_MAX_SCAN_SESSIONS,
                    "description": "Recent sessions scanned per source."
                },
                "exhaustive": {
                    "type": "boolean",
                    "description": "Search every session, not just the recent indexed subset. Slower."
                }
            },
            "required": []
        })
    }

    async fn execute(&self, input: Value, ctx: ToolContext) -> Result<ToolOutput> {
        let params: SearchInput = serde_json::from_value(input)?;
        if params.mode == SearchMode::Images {
            return search_images(ctx.session_id, params).await;
        }
        if let Some(index) = params.message_index {
            let session_id = ctx.session_id.clone();
            let message =
                tokio::task::spawn_blocking(move || current_message_by_index(&session_id, index))
                    .await??;
            return Ok(ToolOutput::new(message).with_title("session_search"));
        }
        let query_text = &params.query;
        let query = QueryProfile::new(query_text);
        if query.is_empty() {
            return Ok(
                ToolOutput::new("Provide `query` or `message_index`.").with_title("session_search")
            );
        }
        let limit = match validate_bounded_usize(params.limit, DEFAULT_LIMIT, 1, MAX_LIMIT, "limit")
        {
            Ok(limit) => limit,
            Err(message) => return Ok(ToolOutput::new(message).with_title("session_search")),
        };
        let max_per_session = match validate_bounded_usize(
            params.max_per_session,
            DEFAULT_MAX_PER_SESSION,
            1,
            MAX_MAX_PER_SESSION,
            "max_per_session",
        ) {
            Ok(max_per_session) => max_per_session.min(limit),
            Err(message) => return Ok(ToolOutput::new(message).with_title("session_search")),
        };
        let context_before = match validate_bounded_usize(
            params.context_before,
            0,
            0,
            MAX_CONTEXT_MESSAGES,
            "context_before",
        ) {
            Ok(value) => value,
            Err(message) => return Ok(ToolOutput::new(message).with_title("session_search")),
        };
        let context_after = match validate_bounded_usize(
            params.context_after,
            0,
            0,
            MAX_CONTEXT_MESSAGES,
            "context_after",
        ) {
            Ok(value) => value,
            Err(message) => return Ok(ToolOutput::new(message).with_title("session_search")),
        };
        let exhaustive = params.exhaustive.unwrap_or(false);
        let max_scan_sessions = match validate_bounded_usize(
            params.max_scan_sessions,
            DEFAULT_MAX_SCAN_SESSIONS,
            1,
            MAX_MAX_SCAN_SESSIONS,
            "max_scan_sessions",
        ) {
            Ok(value) => {
                if exhaustive {
                    usize::MAX
                } else {
                    value
                }
            }
            Err(message) => return Ok(ToolOutput::new(message).with_title("session_search")),
        };
        let role_filter = match parse_role_filter(params.role.as_deref()) {
            Ok(value) => value,
            Err(message) => return Ok(ToolOutput::new(message).with_title("session_search")),
        };
        let source_filter = match normalize_source_filter(params.source.as_deref()) {
            Ok(value) => value,
            Err(message) => return Ok(ToolOutput::new(message).with_title("session_search")),
        };
        let after = match parse_datetime_filter(params.after.as_deref(), "after") {
            Ok(value) => value,
            Err(message) => return Ok(ToolOutput::new(message).with_title("session_search")),
        };
        let before = match parse_datetime_filter(params.before.as_deref(), "before") {
            Ok(value) => value,
            Err(message) => return Ok(ToolOutput::new(message).with_title("session_search")),
        };

        if !query.is_actionable() {
            return Ok(ToolOutput::new(format!(
                "Query '{}' is too generic after removing common stop words. Add at least one distinctive keyword.",
                query_text.trim()
            ))
            .with_title("session_search"));
        }

        let sessions_dir = storage::jcode_dir()?.join("sessions");

        let options = SearchOptions {
            current_session_id: ctx.session_id.clone(),
            working_dir_filter: params.working_dir.clone(),
            limit,
            max_per_session,
            include_current: params.include_current.unwrap_or(false),
            include_tools: params.include_tools.unwrap_or(false),
            include_system: params.include_system.unwrap_or(false),
            include_external: params.include_external.unwrap_or(true),
            role_filter,
            provider_filter: normalize_optional_filter(params.provider),
            model_filter: normalize_optional_filter(params.model),
            source_filter,
            saved_filter: params.saved,
            debug_filter: params.debug,
            canary_filter: params.canary,
            after,
            before,
            context_before,
            context_after,
            max_scan_sessions,
            exhaustive,
        };

        let report = tokio::task::spawn_blocking({
            let session_id = ctx.session_id.clone();
            let query = query.clone();
            let options = options.clone();
            move || search_sessions_blocking(&sessions_dir, &query, &options, &session_id)
        })
        .await??;

        if report.results.is_empty() {
            return Ok(ToolOutput::new(no_results_message(query_text, &options))
                .with_title("session_search"));
        }

        Ok(
            ToolOutput::new(format_results(query_text, &report, &options))
                .with_title("session_search"),
        )
    }
}

async fn search_images(requester: String, params: SearchInput) -> Result<ToolOutput> {
    let limit = validate_bounded_usize(params.limit, DEFAULT_LIMIT, 1, MAX_LIMIT, "limit")
        .map_err(anyhow::Error::msg)?;
    let after =
        parse_datetime_filter(params.after.as_deref(), "after").map_err(anyhow::Error::msg)?;
    let before =
        parse_datetime_filter(params.before.as_deref(), "before").map_err(anyhow::Error::msg)?;
    let rows = tokio::task::spawn_blocking(move || {
        crate::session::image_catalog::search(
            &requester,
            params.session_id.as_deref(),
            Some(params.query.trim()),
            after,
            before,
            limit,
        )
    })
    .await??;
    Ok(ToolOutput::new(serde_json::to_string_pretty(&rows)?).with_title("session_search"))
}
