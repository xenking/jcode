use crate::{CodexCredentials, OpenAIProvider};
use jcode_provider_core::ResolvedCredential;
use tokio::sync::RwLockReadGuard;

impl OpenAIProvider {
    fn identity_accounts() -> Option<Vec<jcode_base::auth::codex::OpenAiAccount>> {
        match jcode_base::auth::codex::list_accounts() {
            Ok(accounts) => Some(accounts),
            Err(error) => {
                jcode_base::logging::warn(&format!(
                    "Cannot read OpenAI OAuth account identities: {error:#}"
                ));
                None
            }
        }
    }

    fn loaded_credentials(&self) -> Option<RwLockReadGuard<'_, CodexCredentials>> {
        if self.is_browser_only() {
            return None;
        }
        match self.credentials.try_read() {
            Ok(credentials) => Some(credentials),
            Err(error) => {
                jcode_base::logging::debug(&format!(
                    "OpenAI account identity deferred while credentials are in use: {error}"
                ));
                None
            }
        }
    }

    pub(super) fn loaded_credential_kind(&self) -> Option<ResolvedCredential> {
        let credentials = self.loaded_credentials()?;
        if credentials.access_token.is_empty() {
            return None;
        }
        Some(if Self::is_chatgpt_mode(&credentials) {
            ResolvedCredential::Oauth
        } else {
            ResolvedCredential::ApiKey
        })
    }

    pub(super) fn loaded_account_label(&self) -> Option<String> {
        let credentials = self.loaded_credentials()?;
        if !Self::is_chatgpt_mode(&credentials) {
            return None;
        }
        let accounts = Self::identity_accounts()?;
        jcode_base::auth::codex::account_label_for_credentials(&accounts, &credentials)
    }

    pub(super) fn loaded_account_email(&self) -> Option<String> {
        let credentials = self.loaded_credentials()?;
        if !Self::is_chatgpt_mode(&credentials) {
            return None;
        }
        Self::identity_accounts()
            .and_then(|accounts| {
                accounts.into_iter().find_map(|account| {
                    let matches = (!credentials.access_token.is_empty()
                        && account.access_token == credentials.access_token)
                        || (!credentials.refresh_token.is_empty()
                            && account.refresh_token == credentials.refresh_token);
                    matches.then_some(account.email).flatten()
                })
            })
            .or_else(|| {
                credentials
                    .id_token
                    .as_deref()
                    .and_then(jcode_base::auth::codex::extract_email)
            })
    }
}
