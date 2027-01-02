use anyhow::Result;

use crate::auth;
use crate::external_auth::{
    can_prompt_for_external_auth, external_auth_blocked_message, prompt_to_trust_external_auth,
};

use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Selection {
    Explicit,
    Auto { has_other_provider: bool },
}

struct Consent {
    name: &'static str,
    login: &'static str,
    available: fn() -> bool,
}

impl Consent {
    /// Explicit and automatic selection share the same trust boundary. In auto
    /// mode, prefer another configured provider and verify the result before use.
    fn enable(
        &self,
        selection: Selection,
        generic: impl FnOnce() -> Option<auth::external::ExternalAuthSource>,
        fallback: impl FnOnce() -> Result<bool>,
    ) -> Result<bool> {
        if (self.available)() {
            return Ok(true);
        }
        if let Selection::Auto {
            has_other_provider: true,
        } = selection
        {
            return Ok(false);
        }
        if let Some(source) = generic() {
            let accepted = self.ask(selection, source.display_name(), &source.path()?, || {
                auth::external::trust_external_auth_source(source)
            })?;
            if accepted || selection != Selection::Explicit {
                return Ok(accepted);
            }
        }
        fallback()
    }

    fn ask(
        &self,
        selection: Selection,
        source: &str,
        path: &Path,
        trust: impl FnOnce() -> Result<()>,
    ) -> Result<bool> {
        if !can_prompt_for_external_auth() {
            let message = external_auth_blocked_message(self.name, source, path, self.login);
            if selection == Selection::Explicit {
                anyhow::bail!(message);
            }
            crate::logging::warn(&message);
            return Ok(false);
        }
        if !prompt_to_trust_external_auth(self.name, source, path)? {
            return Ok(false);
        }
        trust()?;
        Ok(selection == Selection::Explicit || (self.available)())
    }

    fn ask_native(
        &self,
        selection: Selection,
        source: &str,
        path: &Path,
        trust: impl FnOnce() -> Result<()>,
    ) -> Result<bool> {
        let accepted = self.ask(selection, source, path, trust)?;
        anyhow::ensure!(
            accepted || selection != Selection::Explicit,
            "Skipped trusting external {} credentials. Run `{}` to authenticate jcode directly.",
            self.name,
            self.login
        );
        Ok(accepted)
    }
}

pub(super) fn openai(selection: Selection) -> Result<bool> {
    let consent = Consent {
        name: "OpenAI/Codex",
        login: "jcode login --provider openai",
        available: || auth::codex::load_credentials().is_ok(),
    };
    consent.enable(
        selection,
        auth::external::preferred_unconsented_openai_oauth_source,
        || {
            if !auth::codex::has_unconsented_legacy_credentials() {
                return Ok(false);
            }
            consent.ask_native(
                selection,
                "Codex",
                &auth::codex::legacy_auth_file_path()?,
                auth::codex::trust_legacy_auth_for_future_use,
            )
        },
    )
}

pub(super) fn claude(selection: Selection) -> Result<bool> {
    let consent = Consent {
        name: "Claude",
        login: "jcode login --provider claude",
        available: || auth::claude::load_credentials().is_ok(),
    };
    consent.enable(
        selection,
        auth::external::preferred_unconsented_anthropic_oauth_source,
        || {
            let Some(source) = auth::claude::has_unconsented_external_auth() else {
                return Ok(false);
            };
            consent.ask_native(selection, source.display_name(), &source.path()?, || {
                auth::claude::trust_external_auth_source(source)
            })
        },
    )
}

pub(super) fn gemini(selection: Selection) -> Result<bool> {
    let consent = Consent {
        name: "Gemini",
        login: "jcode login --provider gemini",
        available: || auth::gemini::has_api_key() || auth::gemini::load_tokens().is_ok(),
    };
    consent.enable(
        selection,
        auth::external::preferred_unconsented_gemini_oauth_source,
        || {
            if !auth::gemini::has_unconsented_cli_auth() {
                return Ok(false);
            }
            consent.ask_native(
                selection,
                "Gemini CLI",
                &auth::gemini::gemini_cli_oauth_path()?,
                auth::gemini::trust_cli_auth_for_future_use,
            )
        },
    )
}

pub(super) fn copilot(selection: Selection) -> Result<bool> {
    let consent = Consent {
        name: "GitHub Copilot",
        login: "jcode login --provider copilot",
        available: || auth::copilot::load_github_token().is_ok(),
    };
    consent.enable(
        selection,
        || None,
        || {
            let Some(source) = auth::copilot::has_unconsented_external_auth() else {
                return Ok(false);
            };
            consent.ask_native(selection, source.display_name(), &source.path(), || {
                auth::copilot::trust_external_auth_source(source)
            })
        },
    )
}

pub(super) fn cursor(selection: Selection) -> Result<bool> {
    let consent = Consent {
        name: "Cursor",
        login: "jcode login --provider cursor",
        available: || auth::cursor::has_cursor_native_auth(),
    };
    consent.enable(
        selection,
        || None,
        || {
            let Some(source) = auth::cursor::has_unconsented_external_auth() else {
                return Ok(false);
            };
            consent.ask_native(selection, source.display_name(), &source.path()?, || {
                auth::cursor::trust_external_auth_source(source)
            })
        },
    )
}

pub(super) fn ensure_antigravity_auth_allowed_for_explicit_choice() -> Result<()> {
    if auth::antigravity::uses_official_cli() {
        anyhow::ensure!(
            auth::antigravity::official_cli_available(),
            "Official Antigravity CLI not found. Check JCODE_ANTIGRAVITY_CLI."
        );
        return Ok(());
    }
    Consent {
        name: "Antigravity",
        login: "jcode login --provider antigravity",
        available: auth::antigravity::has_cached_auth,
    }
    .enable(
        Selection::Explicit,
        auth::external::preferred_unconsented_antigravity_oauth_source,
        || Ok(false),
    )
    .map(drop)
}

pub(super) fn ensure_grok_build_auth_allowed_for_explicit_choice() -> Result<()> {
    if auth::grok_build::has_cached_login() {
        return Ok(());
    }
    let Some(path) = auth::grok_build::auth_json_path().filter(|path| path.exists()) else {
        return Ok(());
    };
    if !can_prompt_for_external_auth() {
        anyhow::bail!(external_auth_blocked_message(
            "Grok Build",
            "Grok CLI",
            &path,
            "jcode login --provider grok-build"
        ));
    }
    if prompt_to_trust_external_auth("Grok Build", "Grok CLI", &path)? {
        auth::grok_build::trust_cli_auth_for_future_use()?;
        return Ok(());
    }
    anyhow::bail!(
        "Skipped trusting Grok CLI credentials. Run `jcode login --provider grok-build` to authenticate jcode directly."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn auto_never_prompts_when_another_provider_is_configured() {
        for (available, expected) in [(yes as fn() -> bool, true), (no as fn() -> bool, false)] {
            let consent = Consent {
                name: "fixture",
                login: "unused",
                available,
            };
            let ready = consent
                .enable(
                    Selection::Auto {
                        has_other_provider: true,
                    },
                    || panic!("checked external sources"),
                    || panic!("prompted"),
                )
                .unwrap();
            assert_eq!(ready, expected);
        }
        fn yes() -> bool {
            true
        }
        fn no() -> bool {
            false
        }
    }
}
