//! System prompt text per model family or exact model (`[[agents.model_prompts]]`).
//!
//! Built-in family deltas go below user rules. Rules match model IDs by glob
//! and append to or replace the defaults independently of agent profiles.

use crate::config::{AgentsConfig, ModelPromptConfig, ModelPromptMode};
use jcode_message_types::TokenFamily;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FamilyPrompt {
    key: &'static str,
    pub(crate) tools: &'static str,
    pub(crate) use_standard_workflow: bool,
}

pub(crate) const CLAUDE_56: FamilyPrompt = FamilyPrompt {
    key: "claude-5-6",
    tools: "For substantial work, briefly share your plan before the first tool call. Update the user when the plan changes or a slow step starts.
Keep the final report concise. Include what changed, what you verified, failures, and important assumptions or untested parts.
<!-- tools: bash -->Run independent slow checks together when resources allow. Keep the same test coverage.",
    use_standard_workflow: false,
};

const BUILTIN_FAMILY_PROMPTS: [(TokenFamily, FamilyPrompt); 3] = [
    // GPT-6.2-Sol and GPT-6.1-Sol workers use exec for 11.0% and 13.7%
    // of calls. Across families apply_patch errors are 1.2% vs edit's 4.5%.
    (
        TokenFamily::OpenAi,
        FamilyPrompt {
            key: "openai",
            tools: "<!-- tools: apply_patch -->Prefer `apply_patch` for multi-hunk edits.",
            use_standard_workflow: true,
        },
    ),
    // Claude workers use bash for 69–75% of calls and under 1% for agentgrep,
    // exec and batch, so the standard workflow steering is left out.
    (
        TokenFamily::Anthropic,
        FamilyPrompt {
            key: "claude",
            tools: "",
            use_standard_workflow: false,
        },
    ),
    // DeepSeek Flash uses bash for 68.3% of worker calls and under 1% for
    // agentgrep, exec and batch.
    (
        TokenFamily::DeepSeek,
        FamilyPrompt {
            key: "deepseek",
            tools: "",
            use_standard_workflow: false,
        },
    ),
];

/// The model prompt rules that apply to one model.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelPrompt {
    pub(crate) family: Option<&'static FamilyPrompt>,
    /// Replacement for the default instructions (the last matching
    /// `replace` rule wins).
    pub replace: Option<String>,
    /// Texts added after the default instructions, in config order.
    pub append: Vec<String>,
    /// Family workflow and matching user rule indices for the frozen prefix.
    pub key: String,
}

impl ModelPrompt {
    pub fn is_empty(&self) -> bool {
        self.family.is_none() && self.replace.is_none() && self.append.is_empty()
    }
}

fn rule_text(rule: &ModelPromptConfig) -> Option<String> {
    let text = match rule.instructions_file.as_deref() {
        Some(path) => {
            let path = crate::home_path::expand_home(path);
            match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) => {
                    crate::logging::warn(&format!(
                        "[model_prompt] instructions_file {} is unreadable: {error}",
                        path.display()
                    ));
                    return None;
                }
            }
        }
        None => rule.instructions.clone()?,
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Resolve the rules for `provider` / `model`.
pub fn resolve(agents: &AgentsConfig, provider: &str, model: &str) -> ModelPrompt {
    let mut prompt = ModelPrompt::default();
    let mut matched = Vec::new();
    for (index, rule) in agents.matching_model_prompts(provider, model) {
        let Some(text) = rule_text(rule) else {
            continue;
        };
        matched.push(index.to_string());
        match rule.mode {
            ModelPromptMode::Append => prompt.append.push(text),
            ModelPromptMode::Replace => prompt.replace = Some(text),
        }
    }
    if prompt.replace.is_none() {
        let model = model.trim();
        let family = TokenFamily::from_model(model);
        let family = if family == TokenFamily::Generic {
            model
                .split_once(':')
                .map_or(family, |(_, bare)| TokenFamily::from_model(bare))
        } else {
            family
        };
        prompt.family = BUILTIN_FAMILY_PROMPTS
            .iter()
            .find_map(|(candidate, delta)| (*candidate == family).then_some(delta));
        if jcode_provider_core::anthropic::is_native_claude_56(provider, model) {
            prompt.family = Some(&CLAUDE_56);
        }
        if let Some(delta) = prompt.family {
            matched.insert(0, delta.key.to_string());
        }
    }
    prompt.key = matched.join(",");
    prompt
}

#[cfg(test)]
#[path = "model_prompt_tests.rs"]
mod tests;
