use jcode_serverless::TenantId;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};

const ALLOWED_ACCOUNTS_ENV: &str = "JCODE_SERVERLESS_ALLOWED_ACCOUNT_IDS";

pub(super) fn allowed_account_ids() -> Result<Option<Vec<TenantId>>> {
    match jcode_env::var(ALLOWED_ACCOUNTS_ENV) {
        Ok(value) => value
            .split(',')
            .map(|id| TenantId::remote(id.trim()))
            .collect::<Result<Vec<_>>>()
            .map(Some)
            .with_context(|| format!("invalid {ALLOWED_ACCOUNTS_ENV}")),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {ALLOWED_ACCOUNTS_ENV}")),
    }
}

/// Verifies a Jcode account token against the configured `JCODE_API_BASE` and
/// returns its canonical `TenantId`. `None` without a configured backend: the
/// gateway then has no way to verify an account and must not accept one.
pub(super) fn account_verifier_with_storage(
    storage_root: Option<PathBuf>,
    allowed: Option<Vec<TenantId>>,
) -> Option<jcode_serverless::gateway::AccountVerifier> {
    let api_base = crate::subscription_catalog::configured_api_base()?;
    let client = reqwest::Client::new();
    let allowed = allowed.map(Arc::<[TenantId]>::from);
    Some(Arc::new(move |account_token| {
        let client = client.clone();
        let api_base = api_base.clone();
        let storage_root = storage_root.clone();
        let allowed = allowed.clone();
        Box::pin(async move {
            let me = crate::subscription_api::fetch_subscription_me_with(
                &client,
                &api_base,
                &account_token,
            )
            .await
            .map_err(|e| anyhow::anyhow!("Jcode account verification failed: {e}"))?;
            let tenant = TenantId::remote(me.account_id)?;
            anyhow::ensure!(
                allowed.as_deref().is_none_or(|ids| ids.contains(&tenant)),
                "Jcode account is not on the gateway allowlist"
            );
            if let Some(root) = storage_root {
                let store = jcode_serverless::TenantStore::for_tenant(&root, tenant.clone())?;
                let limit = me.serverless.map(|allowance| allowance.limit_seconds);
                tokio::task::spawn_blocking(move || {
                    jcode_serverless::gateway::set_verified_account(
                        &store,
                        limit,
                        &me.tier,
                        me.status.eq_ignore_ascii_case("active"),
                        me.account_created_at_unix_s,
                    )
                })
                .await??;
            }
            Ok(tenant)
        })
    }))
}
