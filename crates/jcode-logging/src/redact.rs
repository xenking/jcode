//! Shared safeguards for previews and saved transcripts.
use crate as logging;
use regex::Regex;
use std::collections::HashSet;
use std::sync::OnceLock;

/// Log a broken static expression instead of failing an entire session.
pub fn compile_static_regex(pattern: &str) -> Option<Regex> {
    match Regex::new(pattern) {
        Ok(regex) => Some(regex),
        Err(err) => {
            logging::error(&format!("failed to compile static message regex: {err}"));
            eprintln!("jcode: failed to compile static regex: {err}");
            None
        }
    }
}

fn compile_static_regexes(patterns: &[&str]) -> Vec<Regex> {
    patterns
        .iter()
        .filter_map(|pattern| compile_static_regex(pattern))
        .collect()
}

fn replace_redaction_matches(text: &mut String, pattern: &Regex, replacement: &str) {
    // Regex already returns a borrowed value when there are no matches. Keep
    // the existing allocation instead of turning that borrow into a full copy
    // for every pattern in the redaction pipeline.
    if let std::borrow::Cow::Owned(replaced) = pattern.replace_all(text.as_str(), replacement) {
        *text = replaced;
    }
}

/// Redact secrets from a short one-line preview of user or agent text, such as
/// a swarm member's status detail or task label.
///
/// Previews differ from persisted tool output in two ways that defeat
/// [`redact_secrets`] alone: whitespace is collapsed, so a `KEY=value`
/// assignment is no longer at the start of a line, and the text is truncated,
/// so a token may be cut below the length the strict patterns require.
pub fn redact_preview_secrets(text: &str) -> String {
    static INLINE_PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    static PARTIAL_TOKEN_PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();

    let mut redacted = text.to_string();
    let inline = INLINE_PATTERNS.get_or_init(|| {
        compile_static_regexes(&[
            // `DB_PASSWORD=...`, `api-key: ...`, `token = "..."` anywhere in the line.
            // The name must end in the keyword, so prose such as
            // `tokenizer: ...` is left alone.
            r#"(?i)\b([A-Za-z0-9_.-]*(?:api[_-]?key|token|secret|password|passwd|pwd|credentials?|cookie)\s*[:=]\s*)(?:"[^"]*"?|'[^']*'?|[^\s,;]+)"#,
            r"(?i)\b(authorization\s*[:=]\s*(?:bearer\s+|basic\s+)?)[^\s,;]+",
            // Credentials embedded in a URL: scheme://user:secret@host
            r"([a-zA-Z][a-zA-Z0-9+.-]*://[^\s/:@]+:)[^\s/@]+@",
        ])
    });
    for (index, re) in inline.iter().enumerate() {
        let replacement = if index == 2 {
            "${1}[REDACTED_SECRET]@"
        } else {
            "${1}[REDACTED_SECRET]"
        };
        replace_redaction_matches(&mut redacted, re, replacement);
    }
    // `redact_secrets` treats a known `KEY=` at line start as owning the rest
    // of the line, which is right for env files but would erase the request
    // that follows an inline credential. End the line after each value already
    // redacted so only the value is removed. Previews collapse whitespace, so
    // turning that newline back into a space loses nothing.
    let mut redacted =
        redact_secrets(&redacted.replace("[REDACTED_SECRET] ", "[REDACTED_SECRET]\n"))
            .replace("[REDACTED_SECRET]\n", "[REDACTED_SECRET] ");
    let partial = PARTIAL_TOKEN_PATTERNS.get_or_init(|| {
        compile_static_regexes(&[
            r"\bsk-[A-Za-z0-9_-]{6,}(?:\.\.\.|…)?",
            r"\b(?:ghp_|github_pat_|gho_|ghs_)[A-Za-z0-9_]{4,}(?:\.\.\.|…)?",
            r"\bxox[baprs]-[A-Za-z0-9-]{4,}(?:\.\.\.|…)?",
            r"\bAKIA[0-9A-Z]{8,}(?:\.\.\.|…)?",
            r"\bAIza[0-9A-Za-z_-]{8,}(?:\.\.\.|…)?",
            r"\beyJ[A-Za-z0-9_-]{10,}[A-Za-z0-9._-]*(?:\.\.\.|…)?",
            r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{6,}(?:\.\.\.|…)?",
        ])
    });
    for re in partial {
        replace_redaction_matches(&mut redacted, re, "[REDACTED_SECRET]");
    }
    redacted
}

/// Redact likely secrets from persisted tool output.
///
/// This is a best-effort safeguard for local session history files. It targets
/// high-confidence token/key patterns and common `KEY=VALUE` assignments used by
/// auth flows.
pub fn redact_secrets(text: &str) -> String {
    // Fast path to avoid regex work for most tool outputs.
    let lower = text.to_ascii_lowercase();

    if !text.contains("sk-")
        && !text.contains("ghp_")
        && !text.contains("github_pat_")
        && !text.contains("AIza")
        && !text.contains("ya29.")
        && !text.contains("xox")
        && !text.contains("AKIA")
        && !text.contains("-----BEGIN ")
        && !text.contains("eyJ")
        && !lower.contains("api_key")
        && !lower.contains("token")
        && !lower.contains("bearer ")
        && !lower.contains("password")
        && !lower.contains("secret")
        && !lower.contains("authorization")
        && !lower.contains("cookie")
    {
        logging::debug("secret redaction fast path skipped regex scan");
        return text.to_string();
    }

    logging::debug(&format!(
        "running secret redaction scan bytes={}",
        text.len()
    ));

    static DIRECT_PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    static ASSIGNMENT_PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();

    let direct_patterns = DIRECT_PATTERNS.get_or_init(|| {
        compile_static_regexes(&[
            r"sk-ant-(?:oat|ort)01-[A-Za-z0-9_-]{20,}",
            r"sk-or-v1-[A-Za-z0-9_-]{20,}",
            r"ghp_[A-Za-z0-9]{20,}",
            r"github_pat_[A-Za-z0-9_]{20,}",
            r"ya29\.[A-Za-z0-9._-]{20,}",
            r"AIza[0-9A-Za-z_-]{20,}",
            r"xox[baprs]-[A-Za-z0-9-]{10,}",
            r"AKIA[0-9A-Z]{16}",
            r"(?i)Bearer\s+[A-Za-z0-9._~+/=-]{20,}",
            r"eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}",
            r"(?s)-----BEGIN (?:RSA |EC |OPENSSH )?PRIVATE KEY-----.*?-----END (?:RSA |EC |OPENSSH )?PRIVATE KEY-----",
        ])
    });

    let assignment_patterns = ASSIGNMENT_PATTERNS.get_or_init(|| {
        compile_static_regexes(&[
            r"(?m)^\s*(OPENROUTER_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(CONIFER_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(OPENCODE_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(OPENCODE_GO_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(ZHIPU_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(ZAI_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(302AI_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(BASETEN_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(CORTECS_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(DEEPSEEK_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(FIRMWARE_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(HF_TOKEN\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(MOONSHOT_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(NEBIUS_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(SCALEWAY_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(STACKIT_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(GROQ_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(MISTRAL_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(PERPLEXITY_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(TOGETHER_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(DEEPINFRA_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(XAI_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(LMSTUDIO_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(OLLAMA_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(CHUTES_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(CEREBRAS_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(VENICE_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(BELVEDIR_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(OPENAI_COMPAT_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(ANTHROPIC_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(OPENAI_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(AZURE_OPENAI_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(CURSOR_API_KEY\s*=\s*)[^\r\n]+",
            r"(?m)^\s*(GITHUB_TOKEN\s*=\s*)[^\r\n]+",
            r"(?im)^\s*([A-Z][A-Z0-9_]*(?:API_KEY|TOKEN|SECRET|PASSWORD|COOKIE)\s*=\s*)[^\r\n]+",
            r"(?im)^\s*(AUTHORIZATION\s*[:=]\s*)[^\r\n]+",
        ])
    });

    let mut redacted = text.to_string();
    let mut redacted_keys: HashSet<String> = [
        "OPENROUTER_API_KEY",
        "CONIFER_API_KEY",
        "OPENCODE_API_KEY",
        "OPENCODE_GO_API_KEY",
        "ZHIPU_API_KEY",
        "ZAI_API_KEY",
        "302AI_API_KEY",
        "BASETEN_API_KEY",
        "CORTECS_API_KEY",
        "DEEPSEEK_API_KEY",
        "FIRMWARE_API_KEY",
        "HF_TOKEN",
        "MOONSHOT_API_KEY",
        "NEBIUS_API_KEY",
        "SCALEWAY_API_KEY",
        "STACKIT_API_KEY",
        "GROQ_API_KEY",
        "MISTRAL_API_KEY",
        "PERPLEXITY_API_KEY",
        "TOGETHER_API_KEY",
        "DEEPINFRA_API_KEY",
        "XAI_API_KEY",
        "LMSTUDIO_API_KEY",
        "OLLAMA_API_KEY",
        "CHUTES_API_KEY",
        "CEREBRAS_API_KEY",
        "VENICE_API_KEY",
        "BELVEDIR_API_KEY",
        "OPENAI_COMPAT_API_KEY",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "AZURE_OPENAI_API_KEY",
        "CURSOR_API_KEY",
        "GITHUB_TOKEN",
    ]
    .iter()
    .map(|k| (*k).to_string())
    .collect();

    for re in direct_patterns {
        replace_redaction_matches(&mut redacted, re, "[REDACTED_SECRET]");
    }

    for re in assignment_patterns {
        replace_redaction_matches(&mut redacted, re, "${1}[REDACTED_SECRET]");
    }

    // Also redact custom API key variable names configured at runtime.
    for source in [
        "JCODE_OPENROUTER_API_KEY_NAME",
        "JCODE_OPENAI_COMPAT_API_KEY_NAME",
    ] {
        let Ok(configured) = jcode_env::var(source) else {
            continue;
        };
        let key_name = configured.trim();
        if key_name.is_empty() {
            continue;
        }

        if !key_name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        {
            logging::warn(&format!(
                "ignoring invalid custom secret key name from {source}"
            ));
            continue;
        }
        if !redacted_keys.insert(key_name.to_owned()) {
            continue;
        }

        let pattern = format!(r"(?m)^\s*({}\s*=\s*)[^\r\n]+", regex::escape(key_name));
        if let Ok(re) = Regex::new(&pattern) {
            logging::debug(&format!(
                "adding custom secret redaction pattern for key={key_name}"
            ));
            replace_redaction_matches(&mut redacted, &re, "${1}[REDACTED_SECRET]");
        }
    }

    if redacted != text {
        logging::info("redacted secrets from message text");
    }

    redacted
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn redaction_replacement_matches_legacy_for_borrowed_owned_and_capture_cases() {
        for pattern in [
            r"token-[A-Za-z0-9]+",
            r"(?m)^(API_KEY=)[^\r\n]+",
            r"不存在",
            r"^$",
        ] {
            let pattern = Regex::new(pattern).unwrap();
            for text in [
                "plain 🦀 output",
                "token-one token-two",
                "API_KEY=private\nnext line",
                "",
            ] {
                for replacement in ["[REDACTED_SECRET]", "${1}[REDACTED_SECRET]", "$$"] {
                    let expected = pattern.replace_all(text, replacement).into_owned();
                    let mut actual = text.to_owned();
                    replace_redaction_matches(&mut actual, &pattern, replacement);
                    assert_eq!(actual, expected);
                }
            }
        }
    }

    #[test]
    fn redaction_replacement_reuses_large_unmatched_buffer() {
        let pattern = Regex::new(r"(?m)^(API_KEY=)[^\r\n]+").unwrap();
        let mut text = "ordinary diagnostic output\n".repeat(40_000);
        let pointer = text.as_ptr();
        let capacity = text.capacity();
        for _ in 0..50 {
            replace_redaction_matches(&mut text, &pattern, "${1}[REDACTED_SECRET]");
            assert_eq!(text.as_ptr(), pointer);
            assert_eq!(text.capacity(), capacity);
        }
        assert!(text.starts_with("ordinary diagnostic output\n"));
    }

    #[test]
    #[ignore = "manual allocation-ownership and timing probe"]
    fn redaction_no_match_copy_probe() {
        let pattern = Regex::new(r"(?m)^(API_KEY=)[^\r\n]+").unwrap();
        let source = "diagnostic token count, not a credential\n".repeat(27_000);
        let mut legacy = source.clone();
        let mut reused = source.clone();
        let mut legacy_replacements = 0;
        let mut reused_replacements = 0;
        let mut legacy_ns = 0;
        let mut reused_ns = 0;
        for iteration in 0..50 {
            for old in if iteration % 2 == 0 {
                [true, false]
            } else {
                [false, true]
            } {
                if old {
                    let pointer = legacy.as_ptr();
                    let at = std::time::Instant::now();
                    legacy = pattern
                        .replace_all(&legacy, "${1}[REDACTED_SECRET]")
                        .into_owned();
                    legacy_ns += at.elapsed().as_nanos();
                    legacy_replacements += usize::from(pointer != legacy.as_ptr());
                } else {
                    let pointer = reused.as_ptr();
                    let at = std::time::Instant::now();
                    replace_redaction_matches(&mut reused, &pattern, "${1}[REDACTED_SECRET]");
                    reused_ns += at.elapsed().as_nanos();
                    reused_replacements += usize::from(pointer != reused.as_ptr());
                }
            }
        }
        assert_eq!(legacy, source);
        assert_eq!(reused, source);
        assert_eq!(legacy_replacements, 50);
        assert_eq!(reused_replacements, 0);
        eprintln!(
            "redaction_no_match bytes={} iterations=50 legacy_storage_replacements={legacy_replacements} reused_storage_replacements={reused_replacements} legacy_ns={legacy_ns} reused_ns={reused_ns}",
            source.len()
        );
    }
}
