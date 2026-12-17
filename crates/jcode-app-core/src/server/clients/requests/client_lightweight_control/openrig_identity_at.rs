use super::*;

pub(super) async fn openrig_host_identity_at(url: &str) -> Option<String> {
    static CLIENT: std::sync::LazyLock<Option<reqwest::Client>> = std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            // This endpoint is fixed to loopback HTTP. Don't open the OS trust store.
            .tls_built_in_root_certs(false)
            .timeout(std::time::Duration::from_millis(750))
            .build()
            .ok()
    });
    let client = CLIENT.as_ref()?;
    let mut response = client.get(url).send().await.ok()?.error_for_status().ok()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > 16384 {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let body: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let id = body.get("selfHostId")?.as_str()?;
    if id.is_empty() || id.trim() != id || id.chars().any(char::is_control) {
        return None;
    }
    Some(id.to_owned())
}
