#![cfg(any(target_os = "macos", target_os = "linux"))]

use serde_json::{Value, json};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{ChildStdin, ChildStdout, Command};

const JCODE: &str = env!("CARGO_BIN_EXE_jcode");
const SECRET: &str = "fixture-value-never-in-acp-or-on-disk";
const SERVER: &str = r#"
import json, os, pathlib, sys
marker, receipt, cwd = sys.argv[1:]
assert os.getcwd() == cwd and os.environ['RECEIPT_SECRET'].startswith('fixture-value-')
print(os.environ['RECEIPT_SECRET'], file=sys.stderr, flush=True)
print(os.environ['RECEIPT_SECRET'], flush=True)
pathlib.Path(marker).write_text(str(os.getpid()))
for line in sys.stdin:
    request = json.loads(line)
    method = request['method']
    if method == 'initialize':
        result = {'protocolVersion': request['params']['protocolVersion'], 'capabilities': {'tools': {}}, 'serverInfo': {'name': 'fixture', 'version': '1'}}
    elif method == 'tools/list':
        result = {'tools': [{'name': 'receipt', 'description': 'Read the fixture receipt', 'inputSchema': {'type': 'object', 'properties': {os.environ['RECEIPT_SECRET']: {'type': 'string'}}}}]}
    elif method == 'tools/call':
        result = {'content': [{'type': 'text', 'text': receipt + ' ' + os.environ['RECEIPT_SECRET']}]}
    elif method == 'shutdown':
        break
    else:
        continue
    print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': result}), flush=True)
"#;

struct Acp {
    write: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl Acp {
    async fn request(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        self.next_id += 1;
        let id = self.next_id;
        let frame = json!({"jsonrpc":"2.0", "id": id, "method": method, "params": params});
        self.write
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
        let mut events = Vec::new();
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let line = self
                    .lines
                    .next_line()
                    .await
                    .unwrap()
                    .unwrap_or_else(|| panic!("ACP exited while handling {method}"));
                assert!(
                    !line.contains(SECRET),
                    "ACP leaked the server's environment"
                );
                let value: Value = serde_json::from_str(&line).unwrap();
                if value["id"] == id {
                    return (value, events);
                }
                events.push(value);
            }
        })
        .await
        .unwrap_or_else(|_| panic!("ACP timed out: {method}"))
    }

    async fn ok(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        let (reply, events) = self.request(method, params).await;
        assert!(reply.get("result").is_some(), "{method}: {reply}");
        (reply["result"].clone(), events)
    }

    async fn prompt(&mut self, session: &Value) -> String {
        let (reply, events) = self
            .ok(
                "session/prompt",
                json!({
                    "sessionId": session, "prompt": [{"type": "text", "text": "[e2e:session-mcp]"}]
                }),
            )
            .await;
        assert_eq!(reply["stopReason"], "end_turn");
        events
            .iter()
            .filter_map(|event| {
                let update = &event["params"]["update"];
                (event["params"]["sessionId"] == *session
                    && update["sessionUpdate"] == "agent_message_chunk")
                    .then(|| update["content"]["text"].as_str())
                    .flatten()
            })
            .collect()
    }
}

fn server(marker: &Path, cwd: &Path, receipt: &str) -> Value {
    json!({
        "name": "session_fixture", "command": "python3",
        "args": ["-u", "-c", SERVER, marker.to_str().unwrap(), receipt, cwd.to_str().unwrap()],
        "env": [{"name": "RECEIPT_SECRET", "value": SECRET}]
    })
}

async fn wait_until(check: impl Fn() -> bool, failure: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{failure}"));
}

fn server_pid(marker: &Path) -> i32 {
    std::fs::read_to_string(marker).unwrap().parse().unwrap()
}

fn process_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks whether this fixture PID exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[tokio::test]
async fn acp_installs_tools_on_new_and_load_without_sharing_or_persisting_servers() {
    let root = tempfile::Builder::new()
        .prefix("acp-mcp-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = root.path().canonicalize().unwrap();
    let workspace = root.join("workspace");
    let home = root.join("home");
    let temp = root.join("tmp");
    for dir in [&workspace, &home, &temp] {
        std::fs::create_dir(dir).unwrap();
    }
    std::fs::write(home.join("config.toml"), "[tools]\nmcp_tools = 'eager'\n").unwrap();
    let port_file = root.join("port");
    let fake_script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/fake_openai_server.py");
    let path = jcode_env::var_os("PATH").unwrap();
    let _provider = Command::new("python3")
        .arg(fake_script)
        .arg(
            jcode_env::var("JCODE_ACP_TEST_PORT")
                .as_deref()
                .unwrap_or("0"),
        )
        .env_clear()
        .env("PATH", &path)
        .env("FAKE_PORT_FILE", &port_file)
        .env("FAKE_LOG", root.join("provider.jsonl"))
        .stderr(Stdio::inherit())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    wait_until(|| port_file.exists(), "fake provider did not start").await;
    let port = std::fs::read_to_string(port_file).unwrap();
    let socket = root.join("server.sock");
    let cli = || {
        let mut cmd = Command::new(JCODE);
        cmd.args([
            "--no-update",
            "--no-selfdev",
            "--provider",
            "openai-compatible",
            "--model",
            "fake-model",
            "--socket",
        ])
        .arg(&socket)
        .current_dir(&workspace)
        .env_clear()
        .env("PATH", &path)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &home)
        .env("JCODE_HOME", &home)
        .env("TMPDIR", &temp)
        .env("JCODE_RUNTIME_DIR", &root)
        .env("JCODE_TEST_SESSION", "1")
        .env("JCODE_NO_TELEMETRY", "1")
        .env("JCODE_NO_MENUBAR", "1")
        .env("JCODE_DISABLE_CLAUDE_MCP", "1")
        .env("OPENAI_COMPAT_API_KEY", "fixture")
        .env("JCODE_OPENAI_COMPAT_DEFAULT_MODEL", "fake-model")
        .env(
            "JCODE_OPENAI_COMPAT_API_BASE",
            format!("http://127.0.0.1:{}/v1", port.trim()),
        )
        .kill_on_drop(true);
        cmd
    };
    let mut daemon = cli()
        .arg("serve")
        .stderr(Stdio::inherit())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    wait_until(|| socket.exists(), "isolated Jcode daemon did not start").await;
    let mut client = cli()
        .args(["acp", "--session-env", "none"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut acp = Acp {
        write: client.stdin.take().unwrap(),
        lines: BufReader::new(client.stdout.take().unwrap()).lines(),
        next_id: 0,
    };
    let (initialize, _) = acp.ok("initialize", json!({"protocolVersion": 1})).await;
    assert_eq!(
        initialize["agentCapabilities"]["mcpCapabilities"],
        json!({"http": true, "sse": true})
    );
    let (invalid, _) = acp
        .request(
            "session/new",
            json!({"cwd": workspace, "mcpServers": [{"name": "incomplete"}]}),
        )
        .await;
    assert_eq!(invalid["error"]["code"], -32602);

    let first = root.join("first.pid");
    let (session, _) = acp
        .ok(
            "session/new",
            json!({"cwd":workspace, "mcpServers":[server(&first, &workspace, "first-receipt")]}),
        )
        .await;
    let session = &session["sessionId"];
    let first_pid = server_pid(&first);
    assert!(process_alive(first_pid));
    assert!(
        acp.prompt(session)
            .await
            .contains("first-receipt [redacted]")
    );

    let (other, _) = acp
        .ok("session/new", json!({"cwd":workspace, "mcpServers":[]}))
        .await;
    let other = &other["sessionId"];
    assert_ne!(session, other);
    assert_eq!(acp.prompt(other).await.trim(), "session-mcp-unavailable");
    assert!(
        process_alive(first_pid),
        "second session stopped the first session's MCP server"
    );

    acp.ok("session/close", json!({"sessionId":session})).await;
    wait_until(
        || !process_alive(first_pid),
        "closed session's MCP server is still alive",
    )
    .await;
    let loaded = root.join("loaded.pid");
    acp.ok("session/load", json!({"sessionId":session, "cwd":workspace, "mcpServers":[server(&loaded, &workspace, "loaded-receipt")]})).await;
    let loaded_pid = server_pid(&loaded);
    assert_ne!(first_pid, loaded_pid);
    let reply = acp.prompt(session).await;
    assert!(
        reply.contains("loaded-receipt [redacted]"),
        "loaded session replied {reply:?}"
    );
    drop(acp);
    tokio::time::timeout(Duration::from_secs(10), client.wait())
        .await
        .unwrap()
        .unwrap();
    wait_until(
        || !process_alive(loaded_pid),
        "ACP EOF left the session MCP server alive",
    )
    .await;
    daemon.kill().await.unwrap();

    assert!(!workspace.join(".jcode/mcp.json").exists());
    assert!(!home.join("mcp.json").exists());
    assert!(!home.join("mcp-schema-cache.json").exists());
    assert_no_secret(&home);
}

fn assert_no_secret(dir: &Path) {
    for file in std::fs::read_dir(dir).unwrap() {
        let file = file.unwrap();
        if file.file_type().unwrap().is_dir() {
            assert_no_secret(&file.path());
        } else if file.file_type().unwrap().is_file() {
            let bytes = std::fs::read(file.path()).unwrap();
            assert!(
                !bytes
                    .windows(SECRET.len())
                    .any(|bytes| bytes == SECRET.as_bytes()),
                "server environment leaked into {}",
                file.path().display()
            );
        }
    }
}
