use super::*;

pub(super) fn cwd_from_params(params: &Value) -> std::result::Result<PathBuf, String> {
    let cwd = match params.get("cwd").and_then(Value::as_str) {
        Some(cwd) if !cwd.trim().is_empty() => PathBuf::from(cwd),
        _ => std::env::current_dir().map_err(|err| err.to_string())?,
    };
    if !cwd.is_absolute() {
        return Err(format!("ACP cwd must be absolute: {}", cwd.display()));
    }
    Ok(cwd)
}

/// A fork may omit `cwd` to keep the saved working directory, but a value it does
/// send must be absolute: the copy is opened by another surface.
pub(super) fn optional_absolute_cwd(
    params: &Value,
) -> std::result::Result<Option<PathBuf>, String> {
    let Some(cwd) = params
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
    else {
        return Ok(None);
    };
    let cwd = PathBuf::from(cwd);
    if !cwd.is_absolute() {
        return Err(format!("ACP cwd must be absolute: {}", cwd.display()));
    }
    Ok(Some(cwd))
}

pub(super) fn required_session_id(params: &Value) -> std::result::Result<String, String> {
    params
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "Missing required sessionId".to_string())
}

pub(super) fn acp_mcp_servers(
    params: &Value,
) -> std::result::Result<Vec<SessionMcpServer>, String> {
    let entries = match params.get("mcpServers") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(entries)) => entries,
        Some(_) => return Err("ACP mcpServers must be an array".into()),
    };
    if !entries.is_empty() && !ACP_SESSION_MCP_SUPPORTED {
        return Err("ACP session MCP is not supported on this platform".into());
    }
    let mut servers = Vec::with_capacity(entries.len());
    let mut names = std::collections::HashSet::new();
    for (index, entry) in entries.iter().enumerate() {
        let invalid = || format!("Invalid ACP mcpServers[{index}] definition");
        let mut entry = entry.as_object().cloned().ok_or_else(invalid)?;
        // ACP v1 stdio is untagged. Also accept an explicit stdio tag.
        entry.entry("type").or_insert_with(|| json!("stdio"));
        let server: SessionMcpServer =
            serde_json::from_value(Value::Object(entry)).map_err(|_| invalid())?;
        use crate::protocol::SessionMcpTransport::{Http, Sse, Stdio};
        let valid = match &server.transport {
            Stdio { command, args, env } => {
                !command.trim().is_empty()
                    && !command.contains('\0')
                    && args.iter().all(|arg| !arg.contains('\0'))
                    && env.iter().all(|var| {
                        !var.name.is_empty()
                            && !var.name.contains(['=', '\0'])
                            && !var.value.contains('\0')
                    })
            }
            Http { url, headers } | Sse { url, headers } => {
                reqwest::Url::parse(url).is_ok_and(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.host().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.fragment().is_none()
                }) && headers.iter().all(|header| {
                    reqwest::header::HeaderName::from_bytes(header.name.as_bytes()).is_ok()
                        && reqwest::header::HeaderValue::from_str(&header.value).is_ok()
                })
            }
        };
        if !valid || server.name.trim().is_empty() || !names.insert(server.name.clone()) {
            return Err(invalid());
        }
        servers.push(server);
    }
    Ok(servers)
}

/// A fork accepts the same options as `session/load`, but Jcode does not support
/// session-scoped MCP or cursors yet. Reject both rather than silently forking
/// the whole session with options the client did not get.
pub(super) fn validate_session_fork_params(params: &Value) -> std::result::Result<(), String> {
    if params
        .get("cursorId")
        .is_some_and(|cursor_id| !cursor_id.is_null())
    {
        return Err("ACP session cursors are not supported".to_string());
    }
    match params.get("mcpServers") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Array(servers)) if servers.is_empty() => Ok(()),
        Some(Value::Array(_)) => {
            Err("ACP session-scoped MCP servers are not supported".to_string())
        }
        Some(_) => Err("ACP mcpServers must be an array".to_string()),
    }
}

/// Read an explicit skill selection from ACP prompt metadata. Accepts
/// `_meta.jcode.skill`, `_meta.jcode.activeSkill`, `_meta.skill`, and
/// `_meta.activeSkill`.
pub(super) fn explicit_skill_from_params(params: &Value) -> Option<String> {
    let meta = params.get("_meta")?;
    [meta.get("jcode"), Some(meta)]
        .into_iter()
        .flatten()
        .flat_map(|object| ["skill", "activeSkill", "active_skill"].map(|key| object.get(key)))
        .flatten()
        .filter_map(Value::as_str)
        .map(|name| name.trim().trim_start_matches(['/', '$']).trim())
        .find(|name| !name.is_empty())
        .map(str::to_string)
}
