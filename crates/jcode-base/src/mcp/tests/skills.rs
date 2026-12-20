use super::super::{McpClient, McpServerConfig};
use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const URI: &str = "skill://team/docs/SKILL.md";
const TEXT: &str = "---\r\nname: docs\r\ndescription: Example — docs\r\nmetadata:\r\n  team: docs\r\n---\r\n# Read me\r\n";

fn entry(uri: &str) -> Value {
    json!({
        "uri":uri,
        "frontmatter":{"name":"docs","description":"Example — docs","metadata":{"team":"docs"}},
        "resources":[{"uri":uri,"size":TEXT.len(),"digest":format!("sha256:{:x}",Sha256::digest(TEXT))}]
    })
}

fn snapshot(value: Value) -> Result<McpSkill> {
    McpSkill::new("library", serde_json::from_value(value)?)
}

fn capabilities() -> Value {
    json!({"resources":{},"extensions":{"io.modelcontextprotocol/skills":{}}})
}

// A scripted server on the real line-oriented transport. Reject extra calls,
// including fetching a resource during discovery, or calling any tool.
pub(in crate::mcp::client) fn server(
    name: &str,
    caps: Value,
    replies: Vec<(&'static str, Value, Value)>,
) -> (McpHandle, tokio::task::JoinHandle<()>) {
    let (to_peer, read) = tokio::io::duplex(8192);
    let (from_peer, mut write) = tokio::io::duplex(8192);
    let config: McpServerConfig =
        serde_json::from_value(json!({"command":"unused","timeout_secs":2})).unwrap();
    let (handle, _, _) = McpClient::stream_handle(name, &config, to_peer, from_peer, false);
    *handle.capabilities.write().unwrap() = serde_json::from_value(caps).unwrap();
    let task = tokio::spawn(async move {
        let mut lines = BufReader::new(read).lines();
        for (method, expected, mut result) in replies {
            let line = lines.next_line().await.unwrap().unwrap();
            let mut request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], method);
            let meta = request["params"]
                .as_object_mut()
                .unwrap()
                .remove("_meta")
                .unwrap();
            assert_eq!(
                meta["io.modelcontextprotocol/protocolVersion"],
                STATELESS_PROTOCOL_VERSION
            );
            assert_eq!(meta["io.modelcontextprotocol/clientInfo"]["name"], "jcode");
            assert!(meta["io.modelcontextprotocol/clientCapabilities"].is_object());
            assert_eq!(request["params"], expected);
            result["resultType"] = json!("complete");
            result["ttlMs"] = json!(30_000);
            result["cacheScope"] = json!("public");
            let response = json!({"jsonrpc":"2.0","id":request["id"],"result":result});
            write
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
        }
        assert!(lines.next_line().await.unwrap().is_none());
    });
    (handle, task)
}

#[tokio::test]
async fn discovery_is_lazy_and_scoped_by_server_and_uri() {
    let other_uri = "github://acme/project/docs/SKILL.md";
    let mut dynamic = entry(other_uri);
    dynamic["resources"] = json!("dynamic");
    let (handle, task) = server(
        "library",
        capabilities(),
        vec![
            (
                "skills/list",
                json!({}),
                json!({"skills":[entry(URI)],"nextCursor":"continue"}),
            ),
            (
                "skills/list",
                json!({"cursor":"continue"}),
                json!({"skills":[dynamic]}),
            ),
            (
                "skills/get",
                json!({"uri":URI}),
                json!({"skill":entry(URI)}),
            ),
            (
                "resources/read",
                json!({"uri":URI}),
                json!({"contents":[{"uri":URI,"text":TEXT}]}),
            ),
        ],
    );
    handle.refresh_tools().await.unwrap();
    let skills = handle.list_skills().await.unwrap();
    assert_eq!(skills.len(), 2);
    assert_eq!(skills[0].server(), "library");
    assert_eq!(skills[0].name(), skills[1].name());
    assert_eq!(skills[0].description(), "Example — docs");
    assert_ne!(skills[0].uri(), skills[1].uri());
    assert!(skills[1].is_dynamic());
    assert!(handle.read_skill(&skills[1]).await.is_err());
    let (other, other_task) = server("different", capabilities(), vec![]);
    assert!(other.read_skill(&skills[0]).await.is_err());
    drop(other);
    other_task.await.unwrap();
    assert_eq!(handle.read_skill(&skills[0]).await.unwrap(), TEXT);
    drop(handle);
    task.await.unwrap();
}

#[tokio::test]
async fn missing_or_partial_capabilities_skip_discovery() {
    for caps in [
        json!({}),
        json!({"resources":{}}),
        json!({"extensions":{"io.modelcontextprotocol/skills":{}}}),
    ] {
        let (handle, task) = server("library", caps, vec![]);
        assert!(handle.list_skills().await.unwrap().is_empty());
        assert!(handle.get_skill(URI).await.is_err());
        drop(handle);
        task.await.unwrap();
    }
}

#[tokio::test]
async fn repeated_cursor_and_changed_manifests_stop_before_loading() {
    let mut changed = entry(URI);
    changed["resources"][0]["size"] = json!(1);
    let page = json!({"skills":[],"nextCursor":"loop"});
    let (handle, task) = server(
        "library",
        capabilities(),
        vec![
            ("skills/list", json!({}), page.clone()),
            ("skills/list", json!({"cursor":"loop"}), page),
            ("skills/get", json!({"uri":URI}), json!({"skill":changed})),
            (
                "skills/get",
                json!({"uri":URI}),
                json!({"skill":entry("skill://other/docs/SKILL.md")}),
            ),
        ],
    );
    assert!(
        handle
            .list_skills()
            .await
            .unwrap_err()
            .to_string()
            .contains("cursor")
    );
    let skill = snapshot(entry(URI)).unwrap();
    assert!(
        handle
            .read_skill(&skill)
            .await
            .unwrap_err()
            .to_string()
            .contains("changed")
    );
    assert!(handle.get_skill(URI).await.is_err());
    drop(handle);
    task.await.unwrap();
}

#[test]
fn raw_bytes_and_all_frontmatter_fields_must_match() {
    let skill = snapshot(entry(URI)).unwrap();
    assert_eq!(
        skill
            .verify(json!({"contents":[{"uri":URI,"blob":STANDARD.encode(TEXT)}]}))
            .unwrap(),
        TEXT
    );
    for result in [
        json!({"contents":[{"uri":URI,"text":TEXT.trim_end()}]}),
        json!({"contents":[{"uri":URI,"text":TEXT.replace("Read","Edit")}]}),
        json!({"contents":[{"uri":"skill://other/SKILL.md","text":TEXT}]}),
        json!({"contents":[{"uri":URI,"text":TEXT},{"uri":URI,"text":TEXT}]}),
        json!({"contents":[{"uri":URI,"text":TEXT,"blob":STANDARD.encode(TEXT)}]}),
    ] {
        assert!(skill.verify(result).is_err());
    }
    let mut other = entry(URI);
    other["frontmatter"]["metadata"]["team"] = json!("changed");
    let err = snapshot(other)
        .unwrap()
        .verify(json!({"contents":[{"uri":URI,"text":TEXT}]}))
        .unwrap_err();
    assert!(err.to_string().contains("frontmatter"));
}

#[test]
fn invalid_or_oversized_manifests_are_rejected() {
    for uri in [
        "skill://team/docs/%2e%2e/file",
        "skill://team/docs-2/file",
        "skill://team/docs/dir%2ffile",
        URI,
    ] {
        let mut e = entry(URI);
        e["resources"]
            .as_array_mut()
            .unwrap()
            .push(entry(uri)["resources"][0].clone());
        assert!(snapshot(e).is_err());
    }
    let mut e = entry(URI);
    e["resources"][0]["size"] = json!(MAX_BYTES + 1);
    assert!(snapshot(e).is_err());
    let mut e = entry(URI);
    e["resources"][0]["digest"] = json!("sha256:broken");
    assert!(snapshot(e).is_err());
    assert!(snapshot(entry("skill://wrong/SKILL.md")).is_err());
}
