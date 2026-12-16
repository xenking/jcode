use super::*;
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

    // The list is read per request, so withdrawing a session hides it at once.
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
