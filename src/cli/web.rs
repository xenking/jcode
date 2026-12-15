//! Open the installed browser UI. Only a single-use invitation enters the fragment.
use crate::gateway::{DeviceRegistry, DeviceScope, GatewayConfig};
use anyhow::{Result, bail};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::time::Duration;

fn local_origin(gateway: &GatewayConfig) -> Result<String> {
    let address = gateway
        .bind_addr
        .parse::<IpAddr>()
        .ok()
        .filter(IpAddr::is_loopback);
    let enabled = gateway.enabled && gateway.harness_enabled && gateway.port != 0;
    if let Some(address) = address.filter(|_| enabled && gateway.port != 80) {
        let origin = format!("http://{}", SocketAddr::new(address, gateway.port));
        if gateway.harness_browser_origin.as_deref() == Some(&origin) {
            return Ok(origin);
        }
    }
    bail!(
        "jcode web requires a direct loopback gateway. Set these values in the daemon's config.toml, restart it, then run jcode web:\n\n\
         [gateway]\nenabled = true\nharness_enabled = true\nbind_addr = \"127.0.0.1\"\nport = 7643\nharness_browser_origin = \"http://127.0.0.1:7643\"\n\n\
         Keep your existing port if different and match it in the origin. For a trusted HTTPS proxy use manual pairing instead."
    )
}

pub(super) async fn run(browser: Option<&Path>) -> Result<()> {
    let origin = local_origin(&crate::config::config().gateway)?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let Ok(response) = http.get(format!("{origin}/")).send().await else {
        bail!("Cannot reach {origin}. Start or restart the configured jcode daemon first.");
    };
    if response.status() != 200
        || !response
            .headers()
            .get("x-jcode-web")
            .is_some_and(|v| v == "1")
    {
        bail!(
            "The gateway at {origin} is not serving Desktop. Check the running daemon's browser origin and install the paired Desktop web bundle."
        );
    }
    let code = {
        let _lock = DeviceRegistry::lock_for_update()?;
        let mut registry = DeviceRegistry::load();
        let code = registry.generate_pairing_code_scoped(DeviceScope::Harness);
        registry.save()?;
        code
    };
    let url = format!("{origin}/#pair={code}");
    let opened = if let Some(program) = browser {
        std::process::Command::new(program)
            .arg(&url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
    } else {
        open::that_detached(&url).is_ok()
    };
    if !opened {
        bail!("Cannot open the browser. Set a default browser or pass --browser PROGRAM.");
    }
    println!("Opening Jcode Desktop at {origin}/");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_pair_is_local_and_must_match_the_listener() {
        let mut config = GatewayConfig::default();
        assert!(local_origin(&config).is_err());
        config.enabled = true;
        config.harness_enabled = true;
        config.bind_addr = "127.0.0.1".into();
        for origin in [
            "https://example.test",
            "http://127.0.0.1:1",
            "http://localhost:7643",
            "http://127.0.0.1:7643/",
        ] {
            config.harness_browser_origin = Some(origin.into());
            assert!(local_origin(&config).is_err());
        }
        config.harness_browser_origin = Some("http://127.0.0.1:7643".into());
        assert_eq!(local_origin(&config).unwrap(), "http://127.0.0.1:7643");
        config.bind_addr = "0.0.0.0".into();
        assert!(local_origin(&config).is_err());
    }
}
