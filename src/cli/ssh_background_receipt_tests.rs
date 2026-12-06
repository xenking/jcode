#[tokio::test]
async fn bridge_forwards_background_tool_before_busy_tool_completes() {
    use crate::protocol::{Request, ServerEvent};

    // Exercise the production remote stdio bridge, not a JSON echo. The
    // mock daemon deliberately keeps its tool unfinished until the client
    // receives the background acknowledgement. Waiting for tool completion
    // (or EOF) before forwarding either direction therefore deadlocks.
    tokio::time::timeout(Duration::from_secs(2), async {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (client, bridge) = tokio::io::duplex(4096);
        let (input, output) = tokio::io::split(bridge);
        let bridge_task = tokio::spawn(bridge_stream(input, output, socket));
        let (finished, finish_tool) = tokio::sync::oneshot::channel();

        let daemon = async {
            let (daemon, _) = listener.accept().await.unwrap();
            let (read, mut write) = daemon.into_split();
            let mut read = BufReader::new(read);
            let mut line = String::new();
            read.read_line(&mut line).await.unwrap();
            assert!(matches!(
                serde_json::from_str::<Request>(&line).unwrap(),
                Request::Ping { id: 0 }
            ));
            write
                .write_all(b"{\"type\":\"pong\",\"id\":0,\"native_ssh_protocol\":1}\n")
                .await
                .unwrap();
            let event = ServerEvent::ToolExec {
                id: "busy-tool".into(),
                name: "bash".into(),
            };
            let frame = serde_json::to_string(&event).unwrap() + "\n";
            write.write_all(frame.as_bytes()).await.unwrap();

            // No ToolDone or further output: the download copy is pending
            // while the upload must still deliver the control request.
            line.clear();
            assert!(read.read_line(&mut line).await.unwrap() > 0);
            assert!(matches!(
                serde_json::from_str::<Request>(&line).unwrap(),
                Request::BackgroundTool { id: 73 }
            ));
            let event = ServerEvent::BackgroundToolResult {
                id: 73,
                moved: true,
                tool_call_id: Some("busy-tool".into()),
                tool_name: Some("bash".into()),
            };
            let frame = serde_json::to_string(&event).unwrap() + "\n";
            write.write_all(frame.as_bytes()).await.unwrap();
            finish_tool.await.unwrap();
            let event = ServerEvent::ToolDone {
                memory: None,
                codemode: None,
                ask: None,
                id: "busy-tool".into(),
                name: "bash".into(),
                output: "finished after background acknowledgement".into(),
                error: None,
            };
            let frame = serde_json::to_string(&event).unwrap() + "\n";
            write.write_all(frame.as_bytes()).await.unwrap();
        };
        let client = async {
            let (read, mut write) = tokio::io::split(client);
            let mut read = BufReader::new(read);
            read_handshake(&mut read).await.unwrap();
            let mut line = String::new();
            read.read_line(&mut line).await.unwrap();
            assert!(matches!(
                serde_json::from_str::<ServerEvent>(&line).unwrap(),
                ServerEvent::ToolExec { id, .. } if id == "busy-tool"
            ));
            let frame = serde_json::to_string(&Request::BackgroundTool { id: 73 }).unwrap() + "\n";
            write.write_all(frame.as_bytes()).await.unwrap();
            // Keep stdin open throughout: interactive requests cannot rely
            // on EOF to flush, and the tool is still blocked on our signal.
            line.clear();
            read.read_line(&mut line).await.unwrap();
            assert!(matches!(
                serde_json::from_str::<ServerEvent>(&line).unwrap(),
                ServerEvent::BackgroundToolResult {
                    id: 73, moved: true, tool_call_id: Some(id), tool_name: Some(name)
                } if id == "busy-tool" && name == "bash"
            ));
            finished.send(()).unwrap();
            line.clear();
            read.read_line(&mut line).await.unwrap();
            assert!(matches!(
                serde_json::from_str::<ServerEvent>(&line).unwrap(),
                ServerEvent::ToolDone { id, .. } if id == "busy-tool"
            ));
            bridge_task.await.unwrap().unwrap();
            drop(write);
        };
        tokio::join!(daemon, client);
    })
    .await
    .expect("native SSH must forward BackgroundTool and its reply while the tool is busy");
}
