//! Optional, read-only discovery for a native turn. No provisioning or grant
//! exchange here. Errors mean ordinary chat, never a retry of a submitted turn.
use super::{GrantLifecycle, expiry};
use crate::serverless_client::{mobile_relay, now_unix_s, trusted_api_base, trusted_gateway};
use crate::subscription_catalog as catalog;
use jcode_serverless::gateway::{TurnRequest, valid_session_id};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

const DEADLINE: Duration = Duration::from_millis(1200);
const MAX_RESPONSE: usize = 16 * 1024;
const TTL: Duration = Duration::from_secs(30);
const ERROR_COOLDOWN: Duration = Duration::from_secs(5);

// The per-lifecycle cache holds only this immutable decision, never a key,
// request, response, or error. The key digest also fences same-account rotation.
#[derive(Clone, Copy)]
pub(in crate::serverless_client) struct Enrollment {
    identity: [u8; 32],
    enabled: bool,
    expires: Instant,
}

struct Login {
    api_base: String,
    identity: [u8; 32],
    bearer: HeaderValue,
}

fn active_login(tenant: &str, gateway: &str) -> Option<Login> {
    login(
        tenant,
        mobile_relay::read_only()
            || mobile_relay::execution()
            || jcode_env::var_os("JCODE_EXECUTION_ACCOUNT_SHA256").is_some(),
        || trusted_api_base(gateway),
        || {
            crate::provider_catalog::load_env_value_from_env_or_config(
                catalog::JCODE_ACCOUNT_ID_ENV,
                catalog::JCODE_ENV_FILE,
            )
        },
        catalog::configured_api_key,
    )
}

fn login(
    tenant: &str,
    restricted: bool,
    api_base: impl FnOnce() -> Option<String>,
    account: impl FnOnce() -> Option<String>,
    token: impl FnOnce() -> Option<String>,
) -> Option<Login> {
    if restricted {
        return None;
    }
    let api_base = api_base()?;
    if account()? != tenant {
        return None;
    }
    let token = token()?;
    if token.is_empty() || token.len() > 4096 || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    let identity = Sha256::new()
        .chain_update(&api_base)
        .chain_update([0])
        .chain_update(tenant)
        .chain_update([0])
        .chain_update(&token)
        .finalize()
        .into();
    let mut bearer = HeaderValue::from_str(&format!("Bearer {token}")).ok()?;
    bearer.set_sensitive(true);
    Some(Login {
        api_base,
        identity,
        bearer,
    })
}

impl GrantLifecycle {
    // This is a local scope check. Only the runtime verifies grant signatures
    // and the actual account behind the bearer.
    fn eligible(&self, gateway: &str, session: &str, grant: &str, request: &TurnRequest) -> bool {
        trusted_gateway(gateway)
            && self.gateway_url == gateway
            && valid_session_id(session)
            && matches!(request.provider.as_str(), "openai" | "anthropic")
            && request.context.as_ref().is_some_and(|context| {
                context.inference_binding.is_none()
                    && !context.worker_owns_loop
                    && !context.worker_handles_tools
            })
            && jcode_serverless::TenantId::remote(&self.tenant_id).is_ok()
            && grant.rsplit_once('.').is_some_and(|(_, sig)| {
                sig.len() == 64 && sig.bytes().all(|b| b.is_ascii_hexdigit())
            })
            && expiry(grant, &self.tenant_id, &request.provider)
                .is_some_and(|exp| exp > now_unix_s())
    }

    pub(in crate::serverless_client) async fn sandbox_enrollment(
        &self,
        gateway: &str,
        session: &str,
        grant: &str,
        request: &TurnRequest,
    ) -> Option<Enrollment> {
        if !self.eligible(gateway, session, grant, request) {
            return None;
        }
        self.enrollment_with(|tenant| active_login(tenant, gateway), discover)
            .await
    }

    async fn enrollment_with<F: Future<Output = Option<bool>>>(
        &self,
        load: impl FnOnce(&str) -> Option<Login>,
        probe: impl FnOnce(Login) -> F,
    ) -> Option<Enrollment> {
        // Coalesce concurrent forks without blocking grant renewal. Load the
        // account after waiting so a queued turn cannot probe a stale login.
        let deadline = Instant::now() + DEADLINE;
        let mut cache = timeout_at(deadline, self.enrollment.lock()).await.ok()?;
        let login = load(&self.tenant_id)?;
        let identity = login.identity;
        if let Some(entry) = *cache
            && entry.fresh_for(identity)
        {
            return entry.enabled.then_some(entry);
        }
        let result = timeout_at(deadline, probe(login)).await.unwrap_or_default();
        let entry = Enrollment {
            identity,
            enabled: result == Some(true),
            expires: Instant::now()
                + if result.is_some() {
                    TTL
                } else {
                    ERROR_COOLDOWN
                },
        };
        *cache = Some(entry);
        entry.enabled.then_some(entry)
    }
}

impl Enrollment {
    fn fresh_for(&self, identity: [u8; 32]) -> bool {
        self.identity == identity && Instant::now() < self.expires
    }

    // The account can change while discovery, worker attachment or turn
    // registration is in flight. Read it again immediately before the POST.
    pub(in crate::serverless_client) fn authorization(
        self,
        lifecycle: &GrantLifecycle,
    ) -> Option<HeaderValue> {
        self.authorize(active_login(&lifecycle.tenant_id, &lifecycle.gateway_url)?)
    }

    fn authorize(self, login: Login) -> Option<HeaderValue> {
        (self.enabled && self.fresh_for(login.identity)).then_some(login.bearer)
    }
}

pub(in crate::serverless_client) fn direct_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(30))
        .build()
}

fn discovery_request(client: &reqwest::Client, login: Login) -> reqwest::RequestBuilder {
    client
        .get(format!("{}/cloud/execution", login.api_base))
        .timeout(DEADLINE)
        .header(AUTHORIZATION, login.bearer)
}

async fn discover(login: Login) -> Option<bool> {
    let client = direct_client().ok()?;
    let response = discovery_request(&client, login).send().await.ok()?;
    read_enrollment(response).await
}

async fn read_enrollment(mut response: reqwest::Response) -> Option<bool> {
    #[derive(serde::Deserialize)]
    struct Status {
        enabled: bool,
    }
    if response.status() != reqwest::StatusCode::OK
        || response
            .content_length()
            .is_some_and(|n| n > MAX_RESPONSE as u64)
    {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_RESPONSE - body.len() {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    // serde also accepts a struct encoded as a sequence. Require the object.
    if !body.trim_ascii_start().starts_with(b"{") {
        return None;
    }
    Some(serde_json::from_slice::<Status>(&body).ok()?.enabled)
}

#[cfg(test)]
#[path = "sandbox_tests.rs"]
mod tests;
