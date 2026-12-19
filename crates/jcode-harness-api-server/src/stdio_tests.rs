//! Exercises the actual stream entry point without touching user's state/socket.
use super::*;

#[tokio::test(flavor = "multi_thread")]
async fn eof_cleanup_cancels_and_archives_only_opted_in_owned_session() {
    use serde_json::json;

    for (enabled, owned) in [(true, true), (true, false), (false, true)] {
        let _home = translate::ScopedJcodeHome::new("stdio-eof-cleanup");
        let archive =
            PathBuf::from(jcode_env::var_os("JCODE_HOME").unwrap()).join("sdk-archive.json");
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (client, bridge) = tokio::io::duplex(8192);
        let (bridge_read, bridge_write) = tokio::io::split(bridge);
        let (client_read, mut client_write) = tokio::io::split(client);
        let mut client_read = BufReader::new(client_read);
        let task = tokio::spawn(run_bridge_stream_with_cleanup(
            bridge_read,
            bridge_write,
            socket,
            None,
            None,
            enabled,
        ));

        tokio::time::timeout(Duration::from_secs(10), async {
            write_json_line(
                &mut client_write,
                &json!({"v":1,"id":1,"req":"hello","min_version":1,"max_version":1,"client":"stdio-eof-test"}),
            )
            .await
            .unwrap();
            let (daemon, _) = listener.accept().await.unwrap();
            let (probe, _) = listener.accept().await.unwrap();
            let mut probe = BufReader::new(probe);
            let mut line = String::new();
            read_frame(&mut probe, &mut line).await.unwrap();
            let ping: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(ping["type"], "ping");
            write_json_line(probe.get_mut(), &json!({"type":"pong","id":ping["id"]}))
                .await
                .unwrap();
            drop(probe);
            read_frame(&mut client_read, &mut line).await.unwrap();
            assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["ev"], "hello_ok");

            let session = "stdio-eof-fixture";
            let request = if owned {
                json!({"v":1,"id":2,"req":"create_session"})
            } else {
                json!({"v":1,"id":2,"req":"attach_session","session_id":session})
            };
            write_json_line(&mut client_write, &request).await.unwrap();
            let (daemon_read, mut daemon_write) = daemon.into_split();
            let mut daemon_read = BufReader::new(daemon_read);
            for kind in ["subscribe", "state", "get_model_catalog"] {
                read_frame(&mut daemon_read, &mut line).await.unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["type"], kind);
                if kind == "state" {
                    write_json_line(
                        &mut daemon_write,
                        &json!({"type":"state","id":request["id"],"session_id":session,"is_processing":true}),
                    )
                    .await
                    .unwrap();
                }
            }
            read_frame(&mut client_read, &mut line).await.unwrap();
            assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["ev"], "attached");
            client_write.shutdown().await.unwrap();

            let expected = enabled && owned;
            let bytes = read_frame(&mut daemon_read, &mut line).await.unwrap();
            if expected {
                assert_ne!(bytes, 0);
                assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["type"], "cancel");
                assert_eq!(read_frame(&mut daemon_read, &mut line).await.unwrap(), 0);
            } else {
                assert_eq!(bytes, 0);
            }
            task.await.unwrap().unwrap();
            if expected {
                let state: Value = serde_json::from_slice(&std::fs::read(&archive).unwrap()).unwrap();
                assert!(state["sessions"][session].is_number());
            } else {
                assert!(!archive.exists());
            }
        })
        .await
        .expect("stdio EOF exchange must finish");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn named_and_legacy_usage_match_published_wire_fixtures() {
    use serde_json::json;
    for supported in [false, true] {
        let root = std::env::temp_dir().join(format!(
            "jcode-tools-{}-{}-{supported}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let socket = root.join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (client, bridge) = tokio::io::duplex(8192);
        let (bridge_read, bridge_write) = tokio::io::split(bridge);
        let task = tokio::spawn(run_bridge_stream(bridge_read, bridge_write, socket));
        let (read, mut write) = tokio::io::split(client);
        let mut read = BufReader::new(read);
        write_json_line(&mut write, &json!({"v":1,"id":1,"req":"hello","min_version":1,"max_version":1,"client":"tool-test","named_token_usage":supported,"supports_tool_output_delta":supported})).await.unwrap();
        // Session transport is untouched by the disposable capability probe.
        let (daemon, _) = listener.accept().await.unwrap();
        let (probe, _) = listener.accept().await.unwrap();
        let mut probe = BufReader::new(probe);
        let mut line = String::new();
        read_frame(&mut probe, &mut line).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"type":"ping","id":0})
        );
        let mut pong = json!({"type":"pong","id":0});
        if supported {
            pong["capabilities"] = json!(["session_tools"]);
        }
        write_json_line(probe.get_mut(), &pong).await.unwrap();
        drop(probe);
        read_frame(&mut read, &mut line).await.unwrap();
        let hello: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            hello["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!("session_tools")),
            supported
        );

        let (daemon_read, mut daemon_write) = daemon.into_split();
        let mut daemon_read = BufReader::new(daemon_read);
        write_json_line(
            &mut write,
            &json!({"v":1,"id":2,"req":"attach_session","session_id":"tool-fixture"}),
        )
        .await
        .unwrap();
        let mut state_id = Value::Null;
        for expected in ["subscribe", "state", "get_model_catalog"] {
            read_frame(&mut daemon_read, &mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["type"], expected);
            if expected == "state" {
                state_id = request["id"].clone();
            }
        }
        write_json_line(
            &mut daemon_write,
            &json!({"type":"state","id":state_id,"session_id":"tool-fixture"}),
        )
        .await
        .unwrap();
        read_frame(&mut read, &mut line).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap()["ev"],
            "attached"
        );
        write_json_line(
            &mut write,
            &json!({"v":1,"id":3,"req":"list_tools","session_id":"tool-fixture"}),
        )
        .await
        .unwrap();
        if supported {
            read_frame(&mut daemon_read, &mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["type"], "list_tools");
            write_json_line(
                &mut daemon_write,
                &json!({"type":"tools","id":request["id"],"tools":[]}),
            )
            .await
            .unwrap();
        }
        // Attachment also emits unsolicited session/model snapshots. Await
        // the correlated reply rather than assuming the next frame is it.
        let reply: Value = loop {
            read_frame(&mut read, &mut line).await.unwrap();
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["reply_to"] == 3 {
                break frame;
            }
        };
        assert_eq!(reply["reply_to"], 3);
        assert_eq!(reply["ev"], if supported { "tools" } else { "error" });
        if !supported {
            assert_eq!(reply["code"], "unknown_request");
        }
        assert!(
            hello["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!("named_token_usage"))
        );
        // These published golden transcripts are consumed by downstream decoder tests.
        let fixture = if supported {
            include_str!("../../../docs/fixtures/bridge-v1/named.ndjson")
        } else {
            include_str!("../../../docs/fixtures/bridge-v1/legacy.ndjson")
        };
        let mut frames = fixture
            .lines()
            .map(|s| serde_json::from_str::<Value>(s).unwrap());
        write_json_line(&mut daemon_write, &json!({"type":"tool_done","id":"read-1","name":"read","output":"first line\nsecond line"})).await.unwrap();
        read_frame(&mut read, &mut line).await.unwrap();
        assert_eq!(
            Some(serde_json::from_str::<Value>(&line).unwrap()),
            frames.next()
        );
        write_json_line(
            &mut daemon_write,
            &json!({"type":"tokens","input":10,"output":3,"cache_read_input":2}),
        )
        .await
        .unwrap();
        read_frame(&mut read, &mut line).await.unwrap();
        let wire: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(Some(&wire), frames.next().as_ref());
        assert!(frames.next().is_none());
        let (input, output, absent) = if supported {
            ("input_tokens", "output_tokens", "output")
        } else {
            ("input", "output", "output_tokens")
        };
        assert_eq!(wire[input], 10);
        assert_eq!(wire[output], 3);
        assert!(wire.get(absent).is_none());
        let decoded: ServerFrame = serde_json::from_value(wire).unwrap();
        assert!(matches!(
            decoded.event,
            ApiEvent::TokenUsage {
                input: 10,
                output: 3,
                prompt_tokens: None,
                cache_read_input: Some(2),
                pricing: None,
                ..
            }
        ));
        // Preserve the breakdown and exact daemon receipt in both naming modes.
        let snapshot = jcode_base::protocol::ServerEvent::TokenUsage {
            response_only: false,
            output_tps_milli: None,
            input: 10,
            output: 3,
            prompt_tokens: Some(54),
            cache_read_input: Some(2),
            cache_creation_input: Some(42),
            pricing: Some(jcode_base::protocol::UsagePricingStatus::Metered { nanos: u64::MAX }),
            cache_write_ttls: Some(jcode_base::message::CacheWriteTtls {
                five_minutes: 12,
                one_hour: 30,
            }),
            effective_budget: None,
        };
        write_json_line(&mut daemon_write, &snapshot).await.unwrap();
        read_frame(&mut read, &mut line).await.unwrap();
        let wire: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(wire[input], 10);
        assert_eq!(wire[output], 3);
        assert_eq!(wire["prompt_tokens"], 54);
        assert_eq!(wire["cache_creation_input"], 42);
        assert_eq!(
            wire["cache_write_ttls"],
            json!({"five_minutes":12,"one_hour":30})
        );
        assert_eq!(
            wire["pricing"],
            json!({"status":"metered","nanos":"18446744073709551615"})
        );
        let decoded: ServerFrame = serde_json::from_value(wire).unwrap();
        assert!(matches!(
            decoded.event,
            ApiEvent::TokenUsage {
                prompt_tokens: Some(54),
                pricing: Some(jcode_harness_api::UsagePricingStatus::Metered { nanos: u64::MAX }),
                ..
            }
        ));
        // Start with an odd byte so the 8 KiB ceiling lands inside a scalar.
        let output = format!("a{}", "🧪\\\n".repeat(4096));
        write_json_line(
            &mut daemon_write,
            &json!({"type":"tool_done","id":"long","name":"read","output":output}),
        )
        .await
        .unwrap();
        let mut reassembled = String::new();
        let mut deltas = 0;
        loop {
            read_frame(&mut read, &mut line).await.unwrap();
            let frame: ServerFrame = serde_json::from_str(&line).unwrap();
            match frame.event {
                ApiEvent::ToolOutputDelta { call_id, delta, .. } => {
                    assert_eq!(call_id, "long");
                    assert!(delta.len() <= 8192);
                    deltas += 1;
                    reassembled.push_str(&delta);
                }
                ApiEvent::ToolDone {
                    call_id, output, ..
                } => {
                    assert_eq!(call_id, "long");
                    reassembled.push_str(&output);
                    break;
                }
                event => panic!("unexpected frame: {event:?}"),
            }
        }
        assert_eq!(reassembled, output);
        assert_eq!(deltas > 0, supported);

        // A local rejection must not poison the old daemon session transport.
        write_json_line(&mut write, &json!({"v":1,"id":4,"req":"ping"}))
            .await
            .unwrap();
        read_frame(&mut daemon_read, &mut line).await.unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["type"], "ping");
        write_json_line(
            &mut daemon_write,
            &json!({"type":"pong","id":request["id"]}),
        )
        .await
        .unwrap();
        read_frame(&mut read, &mut line).await.unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["ev"], "pong");
        write.shutdown().await.unwrap();
        task.await.unwrap().unwrap();
        drop(listener);
        std::fs::remove_dir_all(root).unwrap();
    }
}
