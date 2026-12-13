use crate::tools::{ToolEngine, tool_schemas};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::sync::{Arc, Mutex};

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";

/// Handle one parsed JSON-RPC 2.0 request/notification.
/// Returns `None` for notifications (no `id`) that must not receive a reply.
pub fn handle_jsonrpc_message(engine: &ToolEngine, message: Value) -> Option<Value> {
    let id = message.get("id").cloned();
    let method = match message.get("method").and_then(Value::as_str) {
        Some(m) => m,
        None => {
            return id
                .map(|req_id| jsonrpc_error(req_id, -32600, "Invalid Request: missing method"));
        }
    };
    let params = message.get("params").cloned().unwrap_or_else(|| json!({}));

    // Notifications carry no `id` and never produce a response.
    let req_id = id?;

    match method {
        "initialize" => {
            let protocol_version = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|v| !v.trim().is_empty())
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            Some(jsonrpc_ok(
                req_id,
                json!({
                    "protocolVersion": protocol_version,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "jcode-mcp-bridge",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": "Local stdio MCP bridge to Jcode. --allowed-root, read_only, and tool_allowlist are operational guardrails, not an OS security sandbox. Never auto-approve waiting_user AskRequest or RoutingGate prompts; surface them to the human."
                }),
            ))
        }
        "ping" => Some(jsonrpc_ok(req_id, json!({}))),
        "tools/list" => Some(jsonrpc_ok(req_id, json!({ "tools": tool_schemas() }))),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(jsonrpc_error(
                    req_id,
                    -32602,
                    "Invalid params: missing tool 'name'",
                ));
            };
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match engine.call_tool(name, arguments) {
                Ok(payload) => {
                    let text = serde_json::to_string_pretty(&payload)
                        .unwrap_or_else(|_| payload.to_string());
                    Some(jsonrpc_ok(
                        req_id,
                        json!({
                            "content": [{ "type": "text", "text": text }],
                            "isError": false
                        }),
                    ))
                }
                Err(err) => Some(jsonrpc_ok(
                    req_id,
                    json!({
                        "content": [{ "type": "text", "text": format!("{err:#}") }],
                        "isError": true
                    }),
                )),
            }
        }
        other => Some(jsonrpc_error(
            req_id,
            -32601,
            &format!("Method not found: {other}"),
        )),
    }
}

/// Serve line-delimited JSON-RPC 2.0 MCP over stdin/stdout.
/// Each request runs on a worker thread so a blocking `wait_seconds` call never
/// stalls concurrent `jcode_control_task` or `jcode_list_sessions` calls.
pub fn serve_stdio(engine: Arc<ToolEngine>) -> anyhow::Result<()> {
    let stdin = std::io::stdin();
    let stdout = Arc::new(Mutex::new(std::io::stdout()));
    let mut reader = BufReader::new(stdin.lock());
    let mut line = String::new();
    let mut workers = Vec::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let parsed: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                write_json_line(
                    &stdout,
                    &jsonrpc_error(Value::Null, -32700, &format!("Parse error: {err}")),
                );
                continue;
            }
        };

        // Keep handshake/list instantaneous and ordered on the main loop;
        // dispatch tool calls concurrently so wait_seconds does not block control calls.
        let is_tool_call = parsed.get("method").and_then(Value::as_str) == Some("tools/call");
        if is_tool_call {
            workers.retain(|w: &std::thread::JoinHandle<()>| !w.is_finished());
            let engine = Arc::clone(&engine);
            let stdout = Arc::clone(&stdout);
            workers.push(std::thread::spawn(move || {
                if let Some(reply) = handle_jsonrpc_message(&engine, parsed) {
                    write_json_line(&stdout, &reply);
                }
            }));
        } else if let Some(reply) = handle_jsonrpc_message(&engine, parsed) {
            write_json_line(&stdout, &reply);
        }
    }

    for worker in workers {
        if worker.join().is_err() {
            eprintln!("jcode-mcp-bridge: MCP tool worker thread panicked");
        }
    }
    Ok(())
}

fn write_json_line(stdout: &Mutex<std::io::Stdout>, value: &Value) {
    if let Ok(mut out) = stdout.lock()
        && let Ok(encoded) = serde_json::to_string(value)
        && let Err(err) = writeln!(out, "{encoded}").and_then(|()| out.flush())
        && err.kind() != std::io::ErrorKind::BrokenPipe
    {
        eprintln!("jcode-mcp-bridge: failed to write MCP stdout response: {err}");
    }
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}
