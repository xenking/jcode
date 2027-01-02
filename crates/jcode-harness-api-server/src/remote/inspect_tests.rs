use super::*;
use jcode_harness_api::{
    SESSION_FILE_REPLACE, SESSION_GIT_HEAD, SESSION_GIT_INDEX, SESSION_GIT_VIEW,
};
use serde_json::json;

fn gate(published: &[&str]) -> (Gate, watch::Sender<Arc<BTreeSet<String>>>) {
    let set = published.iter().map(|id| id.to_string()).collect();
    let (tx, rx) = watch::channel(Arc::new(set));
    (Gate::new(rx), tx)
}

fn admit(gate: &mut Gate, request: Value) -> Verdict {
    gate.admit(request.to_string().as_bytes())
}

fn refusal(verdict: Verdict) -> (Option<u64>, ErrorCode) {
    let Verdict::Answer(frame) = verdict else {
        panic!("forwarded a refused request: {verdict:?}");
    };
    let frame = serde_json::to_value(frame).unwrap();
    let code = serde_json::from_value(frame["code"].clone()).unwrap();
    (frame["reply_to"].as_u64(), code)
}

fn forwarded(verdict: Verdict) -> Value {
    let Verdict::Forward(line) = verdict else {
        panic!("refused an allowed request: {verdict:?}");
    };
    assert!(line.ends_with(b"\n"));
    serde_json::from_slice(&line).unwrap()
}

#[test]
fn mutations_are_refused_without_reaching_the_bridge() {
    let (mut gate, _published) = gate(&["shared"]);
    for request in [
        json!({"v":1,"id":7,"req":"create_session"}),
        json!({"v":1,"id":7,"req":"attach_session","session_id":"shared"}),
        json!({"v":1,"id":7,"req":"send_message","text":"hi"}),
        json!({"v":1,"id":7,"req":"runtime_command"}),
        json!({"v":1,"id":7,"req":"session_git","session_id":"shared","action":{"kind":"status"}}),
        json!({"v":1,"id":7,"req":"session_git_head","session_id":"shared"}),
        json!({"v":1,"id":7,"req":"replace_session_file","session_id":"shared"}),
        json!({"v":1,"id":7}),
    ] {
        assert_eq!(
            refusal(admit(&mut gate, request)),
            (Some(7), ErrorCode::PermissionDenied)
        );
    }
    assert!(gate.expected.is_empty());
    assert_eq!(
        refusal(gate.admit(b"not json\n")),
        (None, ErrorCode::InvalidRequest)
    );
}

#[test]
fn hello_and_ping_pass_and_hello_cannot_claim_the_owner_ui() {
    let (mut gate, _published) = gate(&[]);
    let hello = forwarded(admit(
        &mut gate,
        json!({"v":1,"id":1,"req":"hello","client":"jcode-desktop-panel","min_version":1,"max_version":1}),
    ));
    assert_eq!(hello["client"], REMOTE_CLIENT);
    let reply = json!({"reply_to":1,"ev":"hello_ok","capabilities":[
        "sessions","new_unrelated_feature","live_attach",SESSION_GIT_HEAD,SESSION_GIT_VIEW,SESSION_GIT_INDEX,SESSION_FILE_REPLACE,
        "resolve_sessions_v1","desktop_state_v1","desktop_splits_v1","desktop_activity_v1"
    ]});
    let release = gate.release(reply.to_string().as_bytes()).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&release).unwrap()["capabilities"],
        json!(["sessions"])
    );
    assert_eq!(
        forwarded(admit(&mut gate, json!({"v":1,"id":2,"req":"ping"})))["req"],
        "ping"
    );
}

#[test]
fn an_empty_publication_lists_nothing_without_asking_the_bridge() {
    let (mut gate, _published) = gate(&[]);
    let Verdict::Answer(frame) = admit(&mut gate, json!({"v":1,"id":3,"req":"list_sessions"}))
    else {
        panic!("list_sessions reached the bridge with nothing published");
    };
    let frame = serde_json::to_value(frame).unwrap();
    assert_eq!(frame["reply_to"], 3);
    assert_eq!(frame["ev"], "sessions");
    assert_eq!(frame["sessions"], json!([]));
}

#[test]
fn listing_keeps_only_published_sessions_and_applies_the_limit_after() {
    let (mut gate, published) = gate(&["a", "c"]);
    let request = forwarded(admit(
        &mut gate,
        json!({"v":1,"id":4,"req":"list_sessions","limit":1}),
    ));
    assert!(request.get("limit").is_none());
    let reply = json!({
        "v":1,"reply_to":4,"ev":"sessions",
        "sessions":[{"session_id":"b"},{"session_id":"a"},{"session_id":"c"}],
        "workers":{"a":{},"b":{}},
    });
    let released: Value =
        serde_json::from_slice(&gate.release(reply.to_string().as_bytes()).unwrap()).unwrap();
    assert_eq!(released["sessions"], json!([{"session_id":"a"}]));
    assert_eq!(released["workers"], json!({"a":{}}));

    published.send_replace(Arc::new(BTreeSet::from(["c".to_owned()])));
    forwarded(admit(
        &mut gate,
        json!({"v":1,"id":5,"req":"list_sessions"}),
    ));
    let reply = json!({"v":1,"reply_to":5,"ev":"sessions","sessions":[{"session_id":"a"},{"session_id":"c"}]});
    let released: Value =
        serde_json::from_slice(&gate.release(reply.to_string().as_bytes()).unwrap()).unwrap();
    assert_eq!(released["sessions"], json!([{"session_id":"c"}]));
}

#[test]
fn only_replies_to_forwarded_requests_leave_the_gate() {
    let (mut gate, _published) = gate(&[]);
    forwarded(admit(&mut gate, json!({"v":1,"id":2,"req":"ping"})));
    for frame in [
        json!({"v":1,"ev":"session_presence","session_id":"private"}),
        json!({"v":1,"reply_to":9,"ev":"pong"}),
        json!({"v":1,"reply_to":2,"ev":"pong"}),
    ] {
        let released = gate.release(frame.to_string().as_bytes());
        assert_eq!(released.is_some(), frame["reply_to"] == 2, "{frame}");
    }
    assert!(
        gate.release(
            json!({"v":1,"reply_to":2,"ev":"pong"})
                .to_string()
                .as_bytes()
        )
        .is_none()
    );
}

#[test]
fn a_limit_keeps_the_most_recently_updated_published_sessions() {
    let (mut gate, _published) = gate(&["old", "new", "undated"]);
    forwarded(admit(
        &mut gate,
        json!({"v":1,"id":6,"req":"list_sessions","limit":2}),
    ));
    let reply = json!({
        "v":1,"reply_to":6,"ev":"sessions",
        "sessions":[
            {"session_id":"undated"},
            {"session_id":"old","updated_at_ms":100},
            {"session_id":"private","updated_at_ms":900},
            {"session_id":"new","updated_at_ms":200},
        ],
    });
    let released: Value =
        serde_json::from_slice(&gate.release(reply.to_string().as_bytes()).unwrap()).unwrap();
    let ids: Vec<_> = released["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|session| session["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["new", "old"]);
}

#[test]
fn a_reused_request_id_cannot_carry_the_private_session_list_out() {
    let (mut gate, _published) = gate(&["public"]);
    forwarded(admit(
        &mut gate,
        json!({"v":1,"id":7,"req":"list_sessions"}),
    ));
    let (reply_to, code) = refusal(admit(&mut gate, json!({"v":1,"id":7,"req":"ping"})));
    assert_eq!((reply_to, code), (Some(7), ErrorCode::InvalidRequest));

    forwarded(admit(&mut gate, json!({"v":1,"id":8,"req":"ping"})));
    for id in [7, 8] {
        let reply = json!({
            "v":1,"reply_to":id,"ev":"sessions",
            "sessions":[{"session_id":"private"},{"session_id":"public"}],
            "workers":{"private":{},"public":{}},
        });
        let released: Value =
            serde_json::from_slice(&gate.release(reply.to_string().as_bytes()).unwrap()).unwrap();
        assert_eq!(
            released["sessions"],
            json!([{"session_id":"public"}]),
            "id {id}"
        );
        assert_eq!(released["workers"], json!({"public":{}}), "id {id}");
    }
}

/// A bridge that, like the real one, writes each reply in full before it reads
/// the next request.
async fn sequential_bridge(end: tokio::io::DuplexStream, reply_padding: usize) {
    let (read, mut write) = tokio::io::split(end);
    let mut read = BufReader::new(read);
    let mut frame = Vec::new();
    while read_frame_bytes(&mut read, &mut frame).await.unwrap() != 0 {
        let request: Value = serde_json::from_slice(&frame).unwrap();
        frame.clear();
        let reply =
            json!({"v":1,"reply_to":request["id"],"ev":"pong","pad":"x".repeat(reply_padding)});
        write_json_line(&mut write, &reply).await.unwrap();
    }
}

#[tokio::test]
async fn a_bridge_busy_writing_a_reply_does_not_stall_the_stream() {
    const PIPE: usize = 64 * 1024;
    let large = 3 * PIPE;
    let (mut peer, gate_side) = tokio::io::duplex(8 * large);
    let (gate_read, gate_write) = tokio::io::split(gate_side);
    let (gate_bridge, bridge_end) = tokio::io::duplex(PIPE);
    let (_published_tx, published) = watch::channel(Arc::new(BTreeSet::new()));

    for request in [
        json!({"v":1,"id":1,"req":"ping"}),
        json!({"v":1,"id":2,"req":"ping","pad":"x".repeat(large)}),
        json!({"v":1,"id":3,"req":"create_session"}),
    ] {
        write_json_line(&mut peer, &request).await.unwrap();
    }
    let bridge = tokio::spawn(sequential_bridge(bridge_end, large));
    let relay = tokio::spawn(relay(
        BufReader::new(gate_read),
        gate_write,
        gate_bridge,
        published,
    ));

    let (peer_read, mut peer_write) = tokio::io::split(peer);
    let mut peer_read = BufReader::new(peer_read);
    let mut answered = BTreeSet::new();
    let mut frame = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while answered.len() < 3 {
            assert_ne!(
                read_frame_bytes(&mut peer_read, &mut frame).await.unwrap(),
                0
            );
            let reply: Value = serde_json::from_slice(&frame).unwrap();
            frame.clear();
            answered.insert(reply["reply_to"].as_u64().unwrap());
        }
    })
    .await
    .expect("the gate stalled with the bridge mid-reply");
    assert_eq!(answered, BTreeSet::from([1, 2, 3]));

    peer_write.shutdown().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        relay.await.unwrap().unwrap();
        bridge.await.unwrap();
    })
    .await
    .expect("the relay outlived its peer");
}
