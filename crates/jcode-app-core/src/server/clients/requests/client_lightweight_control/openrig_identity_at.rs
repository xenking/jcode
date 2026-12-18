pub(super) async fn openrig_host_identity_at(url: &str) -> Option<String> {
    static CLIENT: std::sync::LazyLock<Result<reqwest::Client, String>> =
        std::sync::LazyLock::new(|| {
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                // This endpoint is fixed to loopback HTTP. Don't open the OS trust store.
                .tls_built_in_root_certs(false)
                .timeout(std::time::Duration::from_millis(750))
                .build()
                .map_err(|error| error.to_string())
        });
    let Ok(client) = &*CLIENT else {
        return None;
    };
    let response = match client.get(url).send().await {
        Ok(response) => match response.error_for_status() {
            Ok(response) => response,
            Err(_) => return None,
        },
        Err(_) => return None,
    };
    let mut response = response;
    let mut bytes = Vec::new();
    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(_) => return None,
        };
        if bytes.len() + chunk.len() > 16384 {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let body: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(body) => body,
        Err(_) => return None,
    };
    let id = body.get("selfHostId")?.as_str()?;
    if id.is_empty() || id.trim() != id || id.chars().any(char::is_control) {
        return None;
    }
    Some(id.to_owned())
}
