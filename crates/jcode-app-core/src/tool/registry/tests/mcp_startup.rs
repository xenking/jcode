use super::*;
use crate::mcp::{McpConfig, McpSchemaCache, SharedMcpPool};
use crate::protocol::ServerEvent;
use serde_json::json;
use std::path::Path;
use std::time::Duration;

const SERVER: &str = r#"
echo started >> "$1"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) result='{"protocolVersion":"2024-11-05","capabilities":{}}' ;;
    *'"tools/list"'*) result='{"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}' ;;
    *'"tools/call"'*)
      tag=$(printf '%s' "$line" | sed -n 's/.*"tag":"\([a-z0-9]*\)".*/\1/p')
      if [ -z "$tag" ]; then tag=called; fi
      echo "$tag" >> "$1.calls"
      if [ "$tag" = hang ]; then continue; fi
      result=$(printf '{"content":[{"type":"text","text":"%s"}]}' "$tag") ;;
    *'"shutdown"'*) break ;;
    *) continue ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;

async fn register(
    home: &Path,
    config: &McpConfig,
) -> (Registry, Arc<SharedMcpPool>, usize, Vec<String>) {
    let registry = Registry::empty();
    let pool = Arc::new(SharedMcpPool::new(config.clone()));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    registry
        .register_mcp_tools_for_dir(
            Some(tx),
            Some(pool.clone()),
            Some("fixture".into()),
            Some(home.into()),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = rx.recv().await {
            if let ServerEvent::McpReady {
                tool_count,
                failed_servers,
                ..
            } = event
            {
                return (registry, pool, tool_count, failed_servers);
            }
        }
        panic!("missing ready notification");
    })
    .await
    .expect("MCP startup timed out")
}

#[tokio::test]
async fn reload_progresses_while_two_discoveries_publish() {
    let sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let home = sandbox.root();
    let gated = format!(
        "touch \"$1.started\"; i=0; while [ ! -f \"$1.go\" ]; do i=$((i+1)); [ $i -lt 500 ] || exit 1; sleep .02; done\n{SERVER}"
    );
    let server = |name: &str| json!({"command":"/bin/sh", "args":["-c",gated,"fixture",home.join(name)], "shared":false});
    let config: McpConfig = serde_json::from_value(json!({"servers": {
        "fast": server("fast"), "slow": server("slow")
    }}))
    .unwrap();
    config.save_to_file(&home.join("mcp.json")).unwrap();
    let registry = Registry::empty();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    registry
        .register_mcp_tools_for_dir(
            Some(tx),
            Some(Arc::new(SharedMcpPool::new(config))),
            Some("fixture".into()),
            Some(home.into()),
        )
        .await;
    let manager = registry.mcp_manager.get().unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !home.join("fast.started").exists() || !home.join("slow.started").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Queue a reload between acquiring the handshake guards and
        // registering the first result. Both readers must make progress.
        let mut reload = std::pin::pin!(manager.write());
        assert!(futures::poll!(&mut reload).is_pending());
        std::fs::write(home.join("fast.go"), "").unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        std::fs::write(home.join("slow.go"), "").unwrap();
        drop(reload.await);
        while let Some(event) = rx.recv().await {
            if let ServerEvent::McpReady {
                tool_count,
                failed_servers,
                ..
            } = event
            {
                assert!(failed_servers.is_empty(), "{failed_servers:?}");
                assert_eq!(tool_count, 2);
                return;
            }
        }
        panic!("missing ready notification");
    })
    .await
    .expect("MCP reload blocked startup discovery");
}

#[tokio::test]
async fn independent_daemons_share_cold_discovery_and_defer_warm_calls() {
    let sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let home = sandbox.root();
    let counter = home.join("starts");
    let config: McpConfig = serde_json::from_value(json!({"servers": {
        "local": {"command":"/bin/sh", "args":["-c", SERVER, "fixture", counter]},
        "off": {"command":"/bin/sh", "args":["-c", SERVER, "fixture", counter], "disabled":true}
    }}))
    .unwrap();
    config.save_to_file(&home.join("mcp.json")).unwrap();
    let starts = || std::fs::read_to_string(&counter).unwrap().lines().count();
    let (a, b) = tokio::join!(register(home, &config), register(home, &config));
    assert_eq!(starts(), 1);
    for (registry, pool, count, failed) in [a, b] {
        assert!(failed.is_empty(), "{failed:?}");
        assert_eq!(count, 1);
        assert!(
            registry
                .tool_names()
                .await
                .contains(&"mcp__local__echo".into())
        );
        pool.disconnect_all().await;
    }

    let mut defs = McpSchemaCache::load()
        .tools_for("local", &config.servers["local"])
        .unwrap()
        .to_vec();
    let mut obsolete = defs[0].clone();
    obsolete.name = "removed".into();
    defs.push(obsolete);
    McpSchemaCache::sync_server("local", &config.servers["local"], &defs);
    let (registry, pool, count, failed) = register(home, &config).await;
    assert!(failed.is_empty());
    assert_eq!(count, 2);
    assert!(!pool.has_connections().await);
    let search = || {
        registry.execute(
            "mcp_search",
            json!({"server":"local"}),
            mcp_test_context(home),
        )
    };
    assert!(search().await.unwrap().output.contains("removed"));
    assert_eq!(starts(), 1, "advertising and searching are process-free");
    for _ in 0..2 {
        let result = registry
            .execute("mcp__local__echo", json!({}), mcp_test_context(home))
            .await
            .unwrap();
        assert_eq!(result.output, "called");
    }
    assert_eq!(starts(), 2, "only the first call starts a helper");
    assert!(!search().await.unwrap().output.contains("removed"));
    assert!(
        !registry
            .tool_names()
            .await
            .contains(&"mcp__local__removed".into())
    );
    pool.disconnect_all().await;
}

#[tokio::test]
async fn failed_mcp_discovery_cools_down_across_pools_but_allows_config_changes() {
    let sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let home = sandbox.root();
    let counter = home.join("starts");
    let mut config: McpConfig = serde_json::from_value(json!({"servers": {
        "local": {"command":"/bin/sh", "args":["-c", "echo bad >> \"$1\"; exit 1", "fixture", counter]}
    }})).unwrap();
    config.save_to_file(&home.join("mcp.json")).unwrap();
    for _ in 0..2 {
        let (_, _, count, failed) = register(home, &config).await;
        assert_eq!(count, 0);
        assert_eq!(failed, ["local"]);
    }
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), "bad\n");
    config.servers.get_mut("local").unwrap().args[1] = SERVER.to_owned();
    config.save_to_file(&home.join("mcp.json")).unwrap();
    let (_, pool, count, failed) = register(home, &config).await;
    assert!(failed.is_empty());
    assert_eq!(count, 1);
    assert_eq!(std::fs::read_to_string(counter).unwrap(), "bad\nstarted\n");
    pool.disconnect_all().await;
}

fn shared_fixture(home: &Path) -> McpConfig {
    serde_json::from_value(json!({"servers": {
        "local": {"command":"/bin/sh", "args":["-c", SERVER, "fixture", home.join("starts")]}
    }}))
    .unwrap()
}

#[tokio::test]
async fn concurrent_pools_multiplex_matching_stdio_only() {
    let sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let home = sandbox.root();
    let config = shared_fixture(home);
    let pools = [(); 3].map(|_| SharedMcpPool::new(config.clone()));
    let starts = || {
        std::fs::read_to_string(home.join("starts"))
            .unwrap()
            .lines()
            .count()
    };
    for connected in futures::future::join_all(pools.iter().map(SharedMcpPool::connect_all)).await {
        assert_eq!(connected, (1, vec![]));
    }
    assert_eq!(starts(), 1);
    futures::future::join_all((0..18).map(|n| {
        let pool = &pools[n % 3];
        async move {
            let tag = n.to_string();
            let result = pool.call_tool("local", "echo", json!({"tag":tag})).await.unwrap();
            assert!(matches!(&result.content[..], [crate::mcp::ContentBlock::Text { text }] if text == &tag));
        }
    })).await;
    let mut different = config.servers["local"].clone();
    different.env.insert("TEST_CONTEXT".into(), "other".into());
    let isolated = SharedMcpPool::new(config.clone());
    isolated.connect_server("local", &different).await.unwrap();
    assert_eq!(starts(), 2, "different launch environments must not attach");
    let mut owned = config.servers["local"].clone();
    owned.shared = false;
    let first = crate::mcp::McpClient::connect("local".into(), &owned)
        .await
        .unwrap();
    let second = crate::mcp::McpClient::connect("local".into(), &owned)
        .await
        .unwrap();
    assert_eq!(starts(), 4, "stateful clients stay independent");
    drop((first, second));
    isolated.disconnect_all().await;
    for pool in pools {
        pool.disconnect_all().await;
    }
}

#[tokio::test]
async fn losing_stdio_owner_fails_pending_call_without_replay_and_recovers() {
    let sandbox = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let home = sandbox.root();
    let config = shared_fixture(home);
    config.save_to_file(&home.join("mcp.json")).unwrap();
    let owner = SharedMcpPool::new(config.clone());
    assert_eq!(owner.connect_all().await, (1, vec![]));
    let peer = Arc::new(SharedMcpPool::new(config));
    let manager = crate::mcp::McpManager::with_shared_pool(peer.clone(), "test".into());
    assert_eq!(
        manager.config().servers["local"].args,
        owner.config().await.servers["local"].args
    );
    let calls = home.join("starts.calls");
    let (pending, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            manager.call_tool("local", "echo", json!({"tag":"hang"})),
            async {
                while !calls.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                owner.disconnect_all().await;
            }
        )
    })
    .await
    .expect("losing the owner must immediately close peers");
    assert!(pending.is_err());
    manager
        .call_tool("local", "echo", json!({"tag":"after"}))
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(calls).unwrap(), "hang\nafter\n");
    assert_eq!(
        std::fs::read_to_string(home.join("starts")).unwrap(),
        "started\nstarted\n"
    );
    peer.disconnect_all().await;
}
