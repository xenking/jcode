//! A Desktop grant belongs to the daemon executing this session's tools.
//! Bind its claim to the same stream that will carry Subscribe. The separate
//! presence connection may have reached another process during a reload.
use super::{BridgeMode, Stream};
use serde_json::Value;

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn claim(mode: BridgeMode, stream: &Stream, pong: &Value) -> Option<String> {
    use jcode_build_support::runtime_generation::{ServingIdentity, validate_serving_identity};
    use jcode_harness_api::desktop_control::LOCAL_SESSION_DAEMON_PREFIX;

    if mode != BridgeMode::LocalSocket {
        return None;
    }
    let owner: ServingIdentity =
        serde_json::from_value(pong.get("daemon_identity")?.clone()).ok()?;
    validate_serving_identity(&owner).ok()?;
    let peer = u32::try_from(jcode_sys::peer_pid(stream).ok()?).ok()?;
    (owner.pid == peer).then(|| format!("{LOCAL_SESSION_DAEMON_PREFIX}{peer}:{}", owner.generation))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn claim(_: BridgeMode, _: &Stream, _: &Value) -> Option<String> {
    None
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn local_session_daemon_requires_the_actual_peer_and_a_local_listener() {
        let (stream, _other) = Stream::pair().unwrap();
        let pid = std::process::id();
        let mut pong = json!({"daemon_identity":{
            "pid":pid, "generation":7, "binary_path":"/test/jcode", "git_hash":"abc123"
        }});
        let local = BridgeMode::LocalSocket;
        assert_eq!(
            claim(local, &stream, &pong),
            Some(format!("local_session_daemon_v1={pid}:7"))
        );
        for mode in [
            BridgeMode::Standard,
            BridgeMode::CleanupOnEof,
            BridgeMode::LiveHandoff,
        ] {
            assert!(claim(mode, &stream, &pong).is_none());
        }
        assert!(claim(local, &stream, &json!({})).is_none());
        pong["daemon_identity"]["generation"] = json!(0);
        assert!(claim(local, &stream, &pong).is_none());
        pong["daemon_identity"]["generation"] = json!(2);
        pong["daemon_identity"]["pid"] = json!(pid + 1);
        assert!(claim(local, &stream, &pong).is_none());
    }
}
