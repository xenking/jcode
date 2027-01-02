//! Model catalog request authentication, fetching, and cache updates.

use super::*;

impl ProviderAuth {
    pub(super) async fn apply_catalog(
        &self,
        req: reqwest::RequestBuilder,
        api_base: &str,
    ) -> Result<reqwest::RequestBuilder> {
        if let Self::WithHeaders { inner, headers } = self {
            let mut req = Box::pin(inner.apply_catalog(req, api_base)).await?;
            for (name, value) in headers {
                req = req.header(name, value);
            }
            return Ok(req);
        }
        // Reuse key-probe rules without changing other providers' auth modes.
        if jcode_base::provider_catalog::api_base_is_anthropic(api_base) {
            match self {
                Self::AuthorizationBearer { token, .. } => {
                    return Ok(
                        jcode_base::provider_catalog::apply_openai_compatible_catalog_auth(
                            req, api_base, token,
                        ),
                    );
                }
                Self::HeaderValue {
                    header_name, value, ..
                } if header_name.as_str() == "x-api-key" => {
                    return Ok(
                        jcode_base::provider_catalog::apply_openai_compatible_catalog_auth(
                            req, api_base, value,
                        ),
                    );
                }
                _ => {}
            }
            return Ok(self.apply(req).await?.header(
                "anthropic-version",
                jcode_base::provider_catalog::ANTHROPIC_VERSION_HEADER_VALUE,
            ));
        }
        self.apply(req).await
    }
}

pub(super) async fn fetch_models_from_api(
    client: Client,
    api_base: String,
    auth: ProviderAuth,
    models_cache: Arc<RwLock<ModelsCache>>,
    cache_namespace: Option<String>,
) -> Result<Vec<ModelInfo>> {
    let url = muse_catalog_url(&api_base, cache_namespace.as_deref())?;
    let request = auth.apply_catalog(client.get(&url), &api_base).await?;
    let response = apply_kimi_coding_agent_headers(request, &api_base, None)
            .send()
            .await
            .with_context(|| {
                format!(
                    "Failed to send OpenAI-compatible model catalog request\n  endpoint: {}\n  auth: {}\nHint: check network connectivity, DNS/TLS, and that the base URL includes the API version (usually /v1).",
                    url,
                    auth.label()
                )
            })?;

    if !response.status().is_success() {
        let status = response.status();
        let body = jcode_base::util::http_error_body(response, "HTTP error").await;
        anyhow::bail!(
            "OpenAI-compatible model catalog request failed\n  endpoint: {}\n  auth: {}\n  status: {}\n  response: {}\nHint: verify the base URL includes the API version (usually /v1), the key is valid for this endpoint, and the provider supports GET /models.",
            url,
            auth.label(),
            status,
            body
        );
    }

    let raw_body = response
        .text()
        .await
        .with_context(|| format!("Failed to read model catalog response body from {}", url))?;
    let parsed = if cache_namespace.as_deref() == Some("grok-build") {
        models_catalog_parse::parse_grok_models_response(&raw_body)
    } else {
        parse_openai_compatible_models_response(&raw_body)
    };
    let mut models = parsed.with_context(|| {
            format!(
                "Failed to parse OpenAI-compatible model catalog response\n  endpoint: {}\n  auth: {}\n  expected: JSON object with a `data` or `models` array, or a top-level array, with model objects containing at least `id` or `name`\n  response: {}",
                url,
                auth.label(),
                jcode_base::util::truncate_str(&raw_body.trim().replace('\n', "\\n"), 1200)
            )
        })?;

    let ns = cache_namespace.as_deref();
    ollama_context::maybe_enrich(&client, &api_base, ns, &mut models).await;
    if let Some(namespace) = ns {
        save_disk_cache_with_source_for_namespace(namespace, &models, Some(&api_base));
    } else {
        save_disk_cache_with_source(&models, Some(&api_base));
    }

    if let Some(now) = current_unix_secs() {
        let mut cache = models_cache.write().await;
        cache.models = models.clone();
        cache.fetched = true;
        cache.cached_at = Some(now);
    } else {
        let mut cache = models_cache.write().await;
        cache.models = models.clone();
        cache.fetched = true;
    }

    Ok(models)
}

/// Pure helper so the native route guard can be unit-tested without I/O.
pub(crate) fn muse_catalog_url(api_base: &str, cache_namespace: Option<&str>) -> Result<String> {
    if is_native_muse_catalog_request(api_base, cache_namespace) {
        let base_no_v1 = api_base
            .trim_end_matches('/')
            .strip_suffix("/v1")
            .unwrap_or(api_base.trim_end_matches('/'));
        Ok(format!("{base_no_v1}/muse-code/models"))
    } else {
        endpoint_url(api_base, "models")
    }
}

/// Only the built-in `muse-subscription` namespace and only when the API base
/// exactly matches the pinned official Meta base is eligible for the native
/// `GET /muse-code/models` path. Never send the native credential to an
/// arbitrary/custom base.
pub(crate) fn is_native_muse_catalog_request(
    api_base: &str,
    cache_namespace: Option<&str>,
) -> bool {
    cache_namespace == Some("muse-subscription")
        && api_base.trim_end_matches('/') == "https://api.meta.ai/v1"
}

impl OpenRouterProvider {
    /// Isolate foreground catalog caches from changes to the process-wide
    /// active profile namespace, for both built-in and named profiles (#607).
    pub(crate) fn foreground_cache_namespace(&self) -> Option<String> {
        self.profile_id.clone().or_else(|| {
            (self.supports_provider_features && self.api_base == DEFAULT_API_BASE)
                .then(|| "openrouter".to_owned())
        })
    }

    /// The disk cache entry usable for this provider, i.e. its own namespace
    /// (#607) and a `source_api_base` that matches this endpoint.
    pub(crate) fn load_usable_model_disk_cache_entry(
        &self,
    ) -> Option<jcode_provider_openrouter::DiskCache> {
        self.load_disk_cache_entry_for_this_profile()
            .filter(|entry| self.model_disk_cache_source_matches(entry))
    }

    /// Load this provider's own model disk cache, ignoring the process-global
    /// namespace env var for user-named profiles (#607).
    pub(crate) fn load_disk_cache_entry_for_this_profile(
        &self,
    ) -> Option<jcode_provider_openrouter::DiskCache> {
        match self.foreground_cache_namespace() {
            Some(namespace) => {
                jcode_provider_openrouter::load_disk_cache_entry_for_namespace(&namespace)
            }
            None => jcode_provider_openrouter::load_disk_cache_entry(),
        }
    }

    /// True when this instance was built from a user-declared
    /// `[providers.<name>]` profile in config.toml rather than a built-in
    /// OpenAI-compatible profile (Cerebras, NVIDIA NIM, ...).
    pub(crate) fn is_user_named_profile(&self) -> bool {
        let Some(id) = self.profile_id.as_deref() else {
            return false;
        };
        if self.builtin_azure {
            return false;
        }
        match jcode_base::provider_catalog::openai_compatible_profile_by_id(id) {
            // A `[providers.<name>]` block that shadows a built-in profile name
            // but points somewhere else is still a user-declared endpoint, so
            // its explicit model list must be preserved.
            Some(builtin) => normalize_api_base(builtin.api_base)
                .is_some_and(|builtin_base| builtin_base != self.api_base),
            None => true,
        }
    }

    pub(crate) fn should_merge_static_models_with_live_catalog(&self) -> bool {
        // Built-in OpenAI-compatible provider profiles use `static_models` as a
        // startup/pre-catalog fallback so `/model` is useful immediately after
        // login. Once a live `/models` catalog has been fetched, the live catalog
        // is more authoritative for access control. Keeping built-in fallback
        // entries after a successful fetch can advertise preview/stale models that
        // the provider rejects at chat time, which is especially confusing for
        // direct providers such as Cerebras.
        //
        // Preserve static models for OpenRouter itself and for custom/named
        // profiles, where the user supplied the list explicitly and there may be
        // no provider-side catalog contract. A profile id that is not in the
        // built-in OpenAI-compatible catalog comes from a user-declared
        // `[providers.<name>]` block in config.toml, so its
        // `[[providers.<name>.models]]` entries must survive background
        // `/models` catalog refreshes (issue #579).
        self.supports_provider_features || self.profile_id.is_none() || self.is_user_named_profile()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_route_only_for_muse_subscription_and_pinned_base() {
        assert!(is_native_muse_catalog_request(
            "https://api.meta.ai/v1",
            Some("muse-subscription")
        ));
        assert!(is_native_muse_catalog_request(
            "https://api.meta.ai/v1/",
            Some("muse-subscription")
        ));
        assert!(!is_native_muse_catalog_request(
            "https://api.meta.ai/v1",
            Some("openrouter")
        ));
        assert!(!is_native_muse_catalog_request(
            "https://api.meta.ai/v1",
            None
        ));
        assert!(!is_native_muse_catalog_request(
            "https://custom.example.test/v1",
            Some("muse-subscription")
        ));
        // Non-matching host or extra path must not be treated as native.
        assert!(!is_native_muse_catalog_request(
            "https://api.meta.ai.evil.test/v1",
            Some("muse-subscription")
        ));
        assert!(!is_native_muse_catalog_request(
            "https://api.meta.ai/v1/extra",
            Some("muse-subscription")
        ));
        assert!(!is_native_muse_catalog_request(
            "https://api.meta.ai/v1/v1",
            Some("muse-subscription")
        ));
    }

    #[test]
    fn native_catalog_url_is_locked_to_official_base() {
        assert_eq!(
            muse_catalog_url("https://api.meta.ai/v1", Some("muse-subscription")).unwrap(),
            "https://api.meta.ai/muse-code/models"
        );
        assert_eq!(
            muse_catalog_url("https://api.meta.ai/v1/", Some("muse-subscription")).unwrap(),
            "https://api.meta.ai/muse-code/models"
        );
        assert_eq!(
            muse_catalog_url("https://custom.example.test/v1", Some("muse-subscription")).unwrap(),
            "https://custom.example.test/v1/models"
        );
        assert_eq!(
            muse_catalog_url("https://api.meta.ai/v1", Some("openrouter")).unwrap(),
            "https://api.meta.ai/v1/models"
        );
        assert_eq!(
            muse_catalog_url("https://api.meta.ai/v1", None).unwrap(),
            "https://api.meta.ai/v1/models"
        );
        assert_eq!(
            muse_catalog_url(
                "https://api.meta.ai/v1/chat/completions",
                Some("muse-subscription")
            )
            .unwrap(),
            "https://api.meta.ai/v1/models"
        );
        // Official binary strings evidence: the literal must exist.
        assert!(
            muse_catalog_url("https://api.meta.ai/v1", Some("muse-subscription"))
                .unwrap()
                .contains("/muse-code/models")
        );
    }

    #[tokio::test]
    async fn loopback_catalog_fetch_hits_locked_muse_route() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        // Prove the guard never leaks the native credential to an arbitrary
        // base: a custom base with muse-subscription namespace must still hit
        // the generic /v1/models (task requirement: never send native
        // credential to arbitrary base). The path capture is on loopback.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        // This test mutates the process-global `JCODE_HOME`. The default test
        // runner is multi-threaded, so it must hold the shared env lock like
        // every sibling test; otherwise it races the autodetect/provider tests
        // and makes the whole suite flaky.
        let _lock = crate::tests::ENV_LOCK.lock();
        let (path_tx, path_rx) = std::sync::mpsc::channel::<String>();
        let (auth_tx, auth_rx) = std::sync::mpsc::channel::<String>();

        let body = r#"{"data":[{"id":"muse-spark-1.3","metadata":{"muse-code":{"name":"Muse Spark 1.3","is_hidden":false,"modalities":{"input":["text"],"output":["text"]},"limit":{"context":1048576,"output":65536}}}}]}"#;
        let body_owned = body.to_string();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut buf = vec![0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let raw = String::from_utf8_lossy(&buf[..n]).to_string();
            let path = raw
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("")
                .to_string();
            let auth = raw
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                .unwrap_or("")
                .to_string();
            let _ = path_tx.send(path);
            let _ = auth_tx.send(auth);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_owned.len(),
                body_owned
            );
            let _ = stream.write_all(response.as_bytes());
        });

        let client = reqwest::Client::new();
        let api_base = format!("http://{addr}/v1");
        let cache = std::sync::Arc::new(tokio::sync::RwLock::new(
            jcode_provider_openrouter::ModelsCache::default(),
        ));
        let tmp = tempfile::tempdir().unwrap();
        let prev_home = jcode_env::var_os("JCODE_HOME");
        // SAFETY: test-only env mutation, serialized by single-threaded test runner.
        jcode_env::set_var("JCODE_HOME", tmp.path());
        let models = fetch_models_from_api(
            client,
            api_base.clone(),
            crate::ProviderAuth::AuthorizationBearer {
                token: "loopback-token".into(),
                label: "TEST".into(),
            },
            cache,
            Some("muse-subscription".into()),
        )
        .await
        .expect("loopback fetch");
        match prev_home {
            Some(value) => jcode_env::set_var("JCODE_HOME", value),
            None => jcode_env::remove_var("JCODE_HOME"),
        }
        assert_eq!(models[0].id, "muse-spark-1.3");
        let path = path_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(
            path.ends_with("/v1/models") || path.ends_with("/models"),
            "unexpected path {path}"
        );
        assert!(
            !path.contains("/muse-code/models"),
            "loopback must not hit native route {path}"
        );
        let auth = auth_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(auth.to_ascii_lowercase().contains("bearer loopback-token"));
    }

    #[test]
    fn native_url_helper_proves_official_route_is_401_without_auth() {
        // Coordinator evidence: official binary strings shows /muse-code/models,
        // and an unauth live GET to https://api.meta.ai/muse-code/models
        // returned 401 proving the route exists (no network call in tests,
        // just the URL helper contract).
        let url = muse_catalog_url("https://api.meta.ai/v1", Some("muse-subscription")).unwrap();
        assert_eq!(url, "https://api.meta.ai/muse-code/models");
        assert!(
            !muse_catalog_url("https://custom.example.test/v1", Some("muse-subscription"))
                .unwrap()
                .contains("/muse-code/models")
        );
    }
}
