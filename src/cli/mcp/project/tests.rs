use super::*;
use serde_json::json;
use std::fs;

fn selected(list: &Catalog, command: Command) -> Action {
    let row = list.servers.iter().find(|s| s.name == "docs").unwrap();
    Action::Server {
        name: row.name.clone(),
        revision: row.revision.clone(),
        command,
    }
}

#[test]
fn isolated_catalog_startup_and_explicit_verified_reads() {
    const FLAG: &str = "TEST_LOCAL_PROJECT_MCP";
    if jcode_env::var_os(FLAG).is_none() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .env_clear()
            .env("PATH", "/bin:/usr/bin")
            .env("HOME", &root)
            .env("JCODE_HOME", root.join(".jcode"))
            .env("JCODE_DISABLE_CLAUDE_MCP", "1")
            .env(FLAG, &root)
            .current_dir(&root)
            .args(["--exact", std::thread::current().name().unwrap()])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(root.join("passed").is_file());
        return;
    }
    let root = std::path::PathBuf::from(jcode_env::var_os(FLAG).unwrap());
    let home = crate::storage::jcode_dir().unwrap();
    assert_eq!(home, root.join(".jcode"));
    fs::create_dir(&home).unwrap();
    let a = root.join("first");
    let b = root.join("second");
    for project in [&a, &b] {
        fs::create_dir(project).unwrap();
    }
    let codex = crate::storage::user_home_path(".codex/config.toml").unwrap();
    assert!(codex.starts_with(&root));
    fs::create_dir_all(codex.parent().unwrap()).unwrap();
    fs::write(codex, "[mcp_servers.unused]\ncommand='never-start'\n").unwrap();
    let file = home.join("mcp.json");
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let mut project=Project::default();
        let list=project.apply(&a,Action::List).await.unwrap();
        assert!(list.servers.is_empty() && !file.exists());
        let source=json!({"mcpServers":{"docs":{"command":"never-start","env":{"TEST":"SYNTHETIC_KEY"}}}}).to_string();
        fs::write(&file,&source).unwrap();
        let mut list=project.apply(&a,Action::List).await.unwrap();
        let wire=serde_json::to_string(&list).unwrap();
        assert!(!wire.contains("SYNTHETIC_KEY") && !wire.contains("never-start") && !wire.contains("fingerprint"));
        let enabled=|dir:&Path| McpConfig::inspect_for_dir(Some(dir)).servers["docs"].is_enabled();
        let stale=selected(&list,Command::Refresh);
        for value in [false,true] {
            let request=selected(&list,Command::Startup{enabled:value});
            list=project.apply(&a,request).await.unwrap();
            assert_eq!(enabled(&a),value);
            assert!(enabled(&b));
            assert_eq!(fs::read_to_string(&file).unwrap(),source);
            if !value {
                assert!(project.apply(&a,selected(&list,Command::Refresh)).await.unwrap_err().contains("disabled"));
            }
        }
        assert!(project.apply(&a,stale).await.unwrap_err().contains("list changed"));
        for uri in ["skill://team/docs","skill://user:secret@team/docs/SKILL.md","skill://team/docs/SKILL.md?token=private","invalid/SKILL.md"] {
            assert!(project.apply(&a,selected(&list,Command::Lookup{uri:uri.into()})).await.unwrap_err().contains("exact skill URI"));
        }
        fs::write(&file, source.replace("never-start","changed")).unwrap();
        assert!(project.apply(&a,selected(&list,Command::Refresh)).await.unwrap_err().contains("configuration changed"));
        for mode in ["ok","bad"] {
            let server=json!({"mcpServers":{"docs":{
                "command":"python3", "args":["-I","-S","-u","-c",SERVER,mode], "timeout_secs":3
            }}});
            fs::write(&file,server.to_string()).unwrap();
            let initial=project.apply(&a,Action::List).await.unwrap();
            list=project.apply(&a,selected(&initial,Command::Refresh)).await.unwrap();
            assert_eq!(list.servers[0].tools[0].name,"verify");
            assert_eq!(list.servers[0].skills.len(),1);
            assert!(list.preview.is_none());
            let wrong=Command::Preview{uri:"skill://else/docs/SKILL.md".into()};
            assert!(project.apply(&a,selected(&list,wrong)).await.unwrap_err().contains("listing"));
            let uri="skill://team/docs/SKILL.md";
            let result=project.apply(&a,selected(&list,Command::Preview{uri:uri.into()})).await;
            if mode=="ok" {
                let preview=result.unwrap().preview.unwrap();
                assert_eq!(preview.uri,uri);
                assert!(preview.text.ends_with("Read this first.\n"));
                list=project.apply(&a,Action::List).await.unwrap();
                let lookup=selected(&list,Command::Lookup{uri:uri.into()});
                let other=project.apply(&a,lookup).await.unwrap().preview.unwrap();
                assert_eq!(other.text,preview.text);
                assert_ne!(other.receipt,preview.receipt);
            } else {
                assert!(result.unwrap_err().contains("verification failed"));
            }
        }
    });
    fs::write(root.join("passed"), "ok").unwrap();
}
// A stdio-only, disposable peer. It never invokes a tool, opens a network
// connection or reads an operator's MCP catalog.
const SERVER: &str = r#"
import sys,json,hashlib
uri='skill://team/docs/SKILL.md'
text='---\nname: docs\ndescription: Fixture\n---\nRead this first.\n'
raw=text.encode('utf-8')
entry={'uri':uri,'frontmatter':{'name':'docs','description':'Fixture'},
       'resources':[{'uri':uri,'size':len(raw),'digest':'sha256:'+hashlib.sha256(raw).hexdigest()}]}
for line in sys.stdin:
    request=json.loads(line)
    if 'id' not in request: continue
    method=request['method']
    if method=='initialize':
        result={'protocolVersion':'2024-11-05',
                'capabilities':{'tools':{},'resources':{},'extensions':{'io.modelcontextprotocol/skills':{}}},
                'serverInfo':{'name':'test','version':'1'}}
    elif method=='tools/list':
        result={'tools':[{'name':'verify','description':'Verify a fixture','inputSchema':{'type':'object'}}]}
    elif method=='skills/list': result={'skills':[entry]}
    elif method=='skills/get':
        assert request['params']['uri']==uri
        result={'skill':entry}
    elif method=='resources/read':
        assert request['params']['uri']==uri
        result={'contents':[{'uri':uri,'text':text.replace('first','later') if sys.argv[1]=='bad' else text}]}
    else: raise AssertionError(method)
    result['resultType']='complete'
    print(json.dumps({'jsonrpc':'2.0','id':request['id'],'result':result}),flush=True)
"#;
