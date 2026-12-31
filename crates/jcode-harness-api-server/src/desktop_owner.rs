//! A Desktop grant belongs to the daemon executing this session's tools.
//! Bind its claim to the same stream that will carry Subscribe. The separate
//! presence connection may have reached another process during a reload.
use super::{BridgeMode, DaemonCapabilities, Stream, read_frame, write_json_line};
use anyhow::{Result, ensure};
use serde_json::Value;

pub(super) async fn capabilities(
    mode: BridgeMode,
    stream: &mut Stream,
    advertised: &[String],
    daemon: &DaemonCapabilities,
) -> Result<(Vec<String>, bool)> {
    if !advertised
        .iter()
        .any(|cap| cap == "openrig_host_identity_v1")
    {
        return Ok((daemon.hello_capabilities(None), false));
    }
    let probe = async {
        write_json_line(
            stream,
            &serde_json::json!({"type":"openrig_host_identity", "id":0}),
        )
        .await?;
        let mut line = String::new();
        read_frame(&mut tokio::io::BufReader::new(&mut *stream), &mut line).await?;
        Ok::<Value, anyhow::Error>(serde_json::from_str(&line)?)
    };
    let reply = tokio::time::timeout(std::time::Duration::from_secs(2), probe).await??;
    let (host, owner) = claims(mode, stream, &reply)?;
    let stored = owner.is_some()
        && daemon.runtime_commands()
        && reply["capabilities"].as_array().is_some_and(|caps| {
            caps.iter().any(|cap| cap == "stored_result_v1")
                && caps.iter().any(|cap| cap == "runtime_commands")
        });
    let mut capabilities = daemon.hello_capabilities(host);
    if stored {
        capabilities.push("stored_result_v1".into());
    }
    capabilities.extend(owner);
    Ok((capabilities, stored))
}

fn claims(
    mode: BridgeMode,
    stream: &Stream,
    reply: &Value,
) -> Result<(Option<String>, Option<String>)> {
    ensure!(
        reply["type"] == "pong" && reply["id"] == 0,
        "invalid OpenRig identity reply"
    );
    let host = reply["capabilities"].as_array().and_then(|caps| {
        let mut claims = caps
            .iter()
            .filter_map(Value::as_str)
            .filter(|cap| cap.starts_with("openrig_self_host_id="));
        let claim = claims.next()?;
        claims.next().is_none().then(|| claim.to_owned())
    });
    let owner = match claim(mode, stream, reply) {
        Ok(owner) => owner,
        Err(error) => {
            diag!("Desktop control disabled: {error}");
            None
        }
    };
    Ok((host, owner))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn claim(mode: BridgeMode, stream: &Stream, pong: &Value) -> Result<Option<String>> {
    use anyhow::Context;
    use jcode_build_support::runtime_generation::{ServingIdentity, validate_serving_identity};
    use jcode_harness_api::desktop_control::LOCAL_SESSION_DAEMON_PREFIX;

    if mode != BridgeMode::LocalSocket {
        return Ok(None);
    }
    let Some(identity) = pong.get("daemon_identity") else {
        return Ok(None);
    };
    let owner: ServingIdentity =
        serde_json::from_value(identity.clone()).context("malformed daemon identity")?;
    validate_serving_identity(&owner).context("invalid daemon identity")?;
    let pid = jcode_sys::peer_pid(stream).context("daemon peer unavailable")?;
    let peer = u32::try_from(pid).context("invalid peer PID")?;
    ensure!(
        owner.pid == peer,
        "daemon identity differs from socket peer"
    );
    Ok(Some(format!(
        "{LOCAL_SESSION_DAEMON_PREFIX}{peer}:{}",
        owner.generation
    )))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn claim(_: BridgeMode, _: &Stream, _: &Value) -> Result<Option<String>> {
    Ok(None)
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
            claim(local, &stream, &pong).unwrap(),
            Some(format!("local_session_daemon_v1={pid}:7"))
        );
        for mode in [
            BridgeMode::OwnerDevice,
            BridgeMode::Standard,
            BridgeMode::CleanupOnEof,
            BridgeMode::LiveHandoff,
        ] {
            assert!(claim(mode, &stream, &pong).unwrap().is_none());
        }
        assert!(claim(local, &stream, &json!({})).unwrap().is_none());
        pong["daemon_identity"]["generation"] = json!(0);
        assert!(claim(local, &stream, &pong).is_err());
        pong["daemon_identity"]["generation"] = json!(2);
        pong["daemon_identity"]["pid"] = json!(pid + 1);
        assert!(claim(local, &stream, &pong).is_err());
    }

    #[tokio::test]
    async fn bad_optional_identity_drops_only_the_desktop_grant() {
        let (stream, _other) = Stream::pair().unwrap();
        let mode = BridgeMode::LocalSocket;
        let host = "openrig_self_host_id=fixture";
        let mut reply = json!({"type":"pong", "id":0, "capabilities":[host],
            "daemon_identity":{"pid":"invalid"}});
        assert_eq!(
            claims(mode, &stream, &reply).unwrap(),
            (Some(host.to_owned()), None)
        );
        reply["capabilities"] = json!([host, "openrig_self_host_id=other"]);
        assert_eq!(claims(mode, &stream, &reply).unwrap(), (None, None));
        reply["id"] = json!(1);
        assert!(claims(mode, &stream, &reply).is_err());
    }
}
