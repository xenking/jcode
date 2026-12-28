use crate::provider_catalog::{
    self as catalog, LoginProviderDescriptor, LoginProviderTarget, OpenAiCompatibleProfile,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ProviderChoice {
    Jcode,
    /// Native Claude (Anthropic OAuth/API). `claude-subprocess` is kept as a
    /// hidden alias for old scripts; the Claude Code CLI subprocess transport
    /// has been removed.
    #[value(alias = "claude-subprocess")]
    Claude,
    #[value(alias = "claude-api", alias = "anthropic-key", alias = "claude-key")]
    AnthropicApi,
    Openai,
    #[value(
        alias = "openai-key",
        alias = "openai-apikey",
        alias = "openai-platform"
    )]
    OpenaiApi,
    Openrouter,
    #[value(alias = "aws-bedrock", alias = "aws_bedrock")]
    Bedrock,
    #[value(alias = "azure-openai", alias = "aoai")]
    Azure,
    #[value(alias = "opencode-zen", alias = "zen")]
    Opencode,
    #[value(alias = "opencodego")]
    OpencodeGo,
    #[value(alias = "z.ai", alias = "z-ai", alias = "zai-coding")]
    Zai,
    #[value(
        alias = "kimi-code",
        alias = "kimi-coding",
        alias = "kimi-coding-plan",
        alias = "kimi-for-coding",
        alias = "moonshot-coding"
    )]
    Kimi,
    #[value(alias = "302.ai")]
    Ai302,
    Baseten,
    #[value(alias = "conifer-api")]
    Conifer,
    Cortecs,
    #[value(alias = "cgc", alias = "comtegra-gpu-cloud")]
    Comtegra,
    Deepseek,
    #[value(alias = "fpt-ai", alias = "fptcloud", alias = "fpt-cloud")]
    Fpt,
    Firmware,
    #[value(alias = "hugging-face", alias = "hf")]
    HuggingFace,
    #[value(alias = "moonshot")]
    MoonshotAi,
    Nebius,
    Scaleway,
    Stackit,
    Groq,
    #[value(alias = "mistralai")]
    Mistral,
    #[value(alias = "pplx")]
    Perplexity,
    #[value(alias = "together", alias = "together-ai")]
    TogetherAi,
    #[value(alias = "deep-infra")]
    Deepinfra,
    #[value(alias = "fireworks-ai", alias = "fireworks.ai")]
    Fireworks,
    #[value(alias = "novita-ai", alias = "novita.ai")]
    Novita,
    #[value(alias = "minimax-ai", alias = "minimaxi")]
    Minimax,
    #[value(alias = "x.ai", alias = "x-ai", alias = "grok")]
    Xai,
    /// Grok Build subscription via the authenticated Grok CLI ACP transport.
    #[value(name = "grok-build")]
    GrokBuild,
    #[value(alias = "nvidia", alias = "nim")]
    NvidiaNim,
    #[value(alias = "xiaomi", alias = "mimo", alias = "xiaomi-mimo-api")]
    XiaomiMimo,
    #[value(
        alias = "meta",
        alias = "muse",
        alias = "muse-spark",
        alias = "meta-model-api",
        alias = "meta-ai"
    )]
    MetaMuse,
    /// Native Muse subscription (experimental opt-in device flow). Distinct
    /// from `MetaMuse`, which is the pay-as-you-go Model API key path; no local
    /// Muse installation is required.
    #[value(name = "muse-subscription", alias = "muse-sub")]
    MuseSubscription,
    #[value(alias = "celeris-ai", alias = "celeris1", alias = "celeris-1")]
    Celeris,
    #[value(alias = "venice-ai", alias = "veniceai", alias = "venice.ai")]
    Venice,
    YoloAuto,
    #[value(alias = "lm-studio")]
    Lmstudio,
    Ollama,
    Chutes,
    #[value(alias = "cerebrascode", alias = "cerberascode")]
    Cerebras,
    #[value(alias = "belvedir.ai", alias = "belvedir-ai")]
    Belvedir,
    #[value(alias = "orca-router")]
    Orcarouter,
    #[value(
        alias = "bailian",
        alias = "aliyun-bailian",
        alias = "coding-plan",
        alias = "alibaba-coding"
    )]
    AlibabaCodingPlan,
    #[value(alias = "compat", alias = "custom")]
    OpenaiCompatible,
    Cursor,
    Copilot,
    Gemini,
    #[value(
        alias = "gemini-key",
        alias = "gemini-apikey",
        alias = "google-ai-studio",
        alias = "ai-studio"
    )]
    GeminiApi,
    Antigravity,
    Google,
    Auto,
}

impl ProviderChoice {
    #[allow(deprecated)]
    pub(in crate::cli) fn startup_model_spec(&self, model: &str, profile: Option<&str>) -> String {
        let model = model.trim();
        if model.contains(':') {
            return model.to_owned();
        }
        if let Some(profile) = profile.map(str::trim).filter(|p| !p.is_empty()) {
            return format!("{profile}:{model}");
        }
        match self {
            Self::Auto => model.to_owned(),
            Self::Copilot if model.contains('@') => model.to_owned(),
            _ => format!("{}:{model}", self.as_arg_value()),
        }
    }

    pub fn as_arg_value(&self) -> &'static str {
        match self {
            Self::Jcode => "jcode",
            Self::Claude => "claude",
            Self::AnthropicApi => "anthropic-api",
            Self::Openai => "openai",
            Self::OpenaiApi => "openai-api",
            Self::Openrouter => "openrouter",
            Self::Bedrock => "bedrock",
            Self::Azure => "azure",
            Self::Opencode => "opencode",
            Self::OpencodeGo => "opencode-go",
            Self::Zai => "zai",
            Self::Kimi => "kimi",
            Self::Ai302 => "302ai",
            Self::Baseten => "baseten",
            Self::Conifer => "conifer",
            Self::Cortecs => "cortecs",
            Self::Comtegra => "comtegra",
            Self::Deepseek => "deepseek",
            Self::Fpt => "fpt",
            Self::Firmware => "firmware",
            Self::HuggingFace => "huggingface",
            Self::MoonshotAi => "moonshotai",
            Self::Nebius => "nebius",
            Self::Scaleway => "scaleway",
            Self::Stackit => "stackit",
            Self::Groq => "groq",
            Self::Mistral => "mistral",
            Self::Perplexity => "perplexity",
            Self::TogetherAi => "togetherai",
            Self::Deepinfra => "deepinfra",
            Self::Fireworks => "fireworks",
            Self::Novita => "novita",
            Self::Minimax => "minimax",
            Self::Xai => "xai",
            Self::GrokBuild => "grok-build",
            Self::NvidiaNim => "nvidia-nim",
            Self::XiaomiMimo => "xiaomi-mimo",
            Self::MetaMuse => "meta-muse",
            Self::MuseSubscription => "muse-subscription",
            Self::Celeris => "celeris",
            Self::Venice => "venice",
            Self::YoloAuto => "yolo-auto",
            Self::Lmstudio => "lmstudio",
            Self::Ollama => "ollama",
            Self::Chutes => "chutes",
            Self::Cerebras => "cerebras",
            Self::Belvedir => "belvedir",
            Self::Orcarouter => "orcarouter",
            Self::AlibabaCodingPlan => "alibaba-coding-plan",
            Self::OpenaiCompatible => "openai-compatible",
            Self::Cursor => "cursor",
            Self::Copilot => "copilot",
            Self::Gemini => "gemini",
            Self::GeminiApi => "gemini-api",
            Self::Antigravity => "antigravity",
            Self::Google => "google",
            Self::Auto => "auto",
        }
    }
}

#[allow(deprecated)]
const PROVIDER_CHOICE_LOGIN_PROVIDERS: &[(ProviderChoice, LoginProviderDescriptor)] = &[
    (ProviderChoice::Jcode, catalog::JCODE_LOGIN_PROVIDER),
    (ProviderChoice::Claude, catalog::CLAUDE_LOGIN_PROVIDER),
    (
        ProviderChoice::AnthropicApi,
        catalog::ANTHROPIC_API_LOGIN_PROVIDER,
    ),
    (ProviderChoice::Openai, catalog::OPENAI_LOGIN_PROVIDER),
    (
        ProviderChoice::OpenaiApi,
        catalog::OPENAI_API_LOGIN_PROVIDER,
    ),
    (
        ProviderChoice::Openrouter,
        catalog::OPENROUTER_LOGIN_PROVIDER,
    ),
    (ProviderChoice::Bedrock, catalog::BEDROCK_LOGIN_PROVIDER),
    (ProviderChoice::Azure, catalog::AZURE_LOGIN_PROVIDER),
    (ProviderChoice::Opencode, catalog::OPENCODE_LOGIN_PROVIDER),
    (
        ProviderChoice::OpencodeGo,
        catalog::OPENCODE_GO_LOGIN_PROVIDER,
    ),
    (ProviderChoice::Zai, catalog::ZAI_LOGIN_PROVIDER),
    (ProviderChoice::Kimi, catalog::KIMI_LOGIN_PROVIDER),
    (ProviderChoice::Ai302, catalog::AI302_LOGIN_PROVIDER),
    (ProviderChoice::Baseten, catalog::BASETEN_LOGIN_PROVIDER),
    (ProviderChoice::Conifer, catalog::CONIFER_LOGIN_PROVIDER),
    (ProviderChoice::Cortecs, catalog::CORTECS_LOGIN_PROVIDER),
    (ProviderChoice::Comtegra, catalog::COMTEGRA_LOGIN_PROVIDER),
    (ProviderChoice::Deepseek, catalog::DEEPSEEK_LOGIN_PROVIDER),
    (ProviderChoice::Fpt, catalog::FPT_LOGIN_PROVIDER),
    (ProviderChoice::Firmware, catalog::FIRMWARE_LOGIN_PROVIDER),
    (
        ProviderChoice::HuggingFace,
        catalog::HUGGING_FACE_LOGIN_PROVIDER,
    ),
    (ProviderChoice::MoonshotAi, catalog::MOONSHOT_LOGIN_PROVIDER),
    (ProviderChoice::Nebius, catalog::NEBIUS_LOGIN_PROVIDER),
    (ProviderChoice::Scaleway, catalog::SCALEWAY_LOGIN_PROVIDER),
    (ProviderChoice::Stackit, catalog::STACKIT_LOGIN_PROVIDER),
    (ProviderChoice::Groq, catalog::GROQ_LOGIN_PROVIDER),
    (ProviderChoice::Mistral, catalog::MISTRAL_LOGIN_PROVIDER),
    (
        ProviderChoice::Perplexity,
        catalog::PERPLEXITY_LOGIN_PROVIDER,
    ),
    (
        ProviderChoice::TogetherAi,
        catalog::TOGETHER_AI_LOGIN_PROVIDER,
    ),
    (ProviderChoice::Deepinfra, catalog::DEEPINFRA_LOGIN_PROVIDER),
    (ProviderChoice::Fireworks, catalog::FIREWORKS_LOGIN_PROVIDER),
    (ProviderChoice::Novita, catalog::NOVITA_LOGIN_PROVIDER),
    (ProviderChoice::Minimax, catalog::MINIMAX_LOGIN_PROVIDER),
    (ProviderChoice::Xai, catalog::XAI_LOGIN_PROVIDER),
    (
        ProviderChoice::GrokBuild,
        catalog::GROK_BUILD_LOGIN_PROVIDER,
    ),
    (
        ProviderChoice::NvidiaNim,
        catalog::NVIDIA_NIM_LOGIN_PROVIDER,
    ),
    (
        ProviderChoice::XiaomiMimo,
        catalog::XIAOMI_MIMO_LOGIN_PROVIDER,
    ),
    (ProviderChoice::MetaMuse, catalog::META_MUSE_LOGIN_PROVIDER),
    (
        ProviderChoice::MuseSubscription,
        catalog::MUSE_SUBSCRIPTION_LOGIN_PROVIDER,
    ),
    (ProviderChoice::Celeris, catalog::CELERIS_LOGIN_PROVIDER),
    (ProviderChoice::Venice, catalog::VENICE_LOGIN_PROVIDER),
    (ProviderChoice::YoloAuto, catalog::YOLO_AUTO_LOGIN_PROVIDER),
    (ProviderChoice::Lmstudio, catalog::LMSTUDIO_LOGIN_PROVIDER),
    (ProviderChoice::Ollama, catalog::OLLAMA_LOGIN_PROVIDER),
    (ProviderChoice::Chutes, catalog::CHUTES_LOGIN_PROVIDER),
    (ProviderChoice::Cerebras, catalog::CEREBRAS_LOGIN_PROVIDER),
    (ProviderChoice::Belvedir, catalog::BELVEDIR_LOGIN_PROVIDER),
    (
        ProviderChoice::Orcarouter,
        catalog::ORCAROUTER_LOGIN_PROVIDER,
    ),
    (
        ProviderChoice::AlibabaCodingPlan,
        catalog::ALIBABA_CODING_PLAN_LOGIN_PROVIDER,
    ),
    (
        ProviderChoice::OpenaiCompatible,
        catalog::OPENAI_COMPAT_LOGIN_PROVIDER,
    ),
    (ProviderChoice::Cursor, catalog::CURSOR_LOGIN_PROVIDER),
    (ProviderChoice::Copilot, catalog::COPILOT_LOGIN_PROVIDER),
    (ProviderChoice::Gemini, catalog::GEMINI_LOGIN_PROVIDER),
    (
        ProviderChoice::GeminiApi,
        catalog::GEMINI_API_LOGIN_PROVIDER,
    ),
    (
        ProviderChoice::Antigravity,
        catalog::ANTIGRAVITY_LOGIN_PROVIDER,
    ),
    (ProviderChoice::Google, catalog::GOOGLE_LOGIN_PROVIDER),
];

#[cfg(test)]
pub(super) fn login_provider_choice_mappings()
-> &'static [(ProviderChoice, LoginProviderDescriptor)] {
    PROVIDER_CHOICE_LOGIN_PROVIDERS
}

pub fn profile_for_choice(choice: &ProviderChoice) -> Option<OpenAiCompatibleProfile> {
    match login_provider_for_choice(choice)?.target {
        LoginProviderTarget::OpenAiCompatible(profile) => Some(profile),
        _ => None,
    }
}

#[allow(deprecated)]
pub fn login_provider_for_choice(choice: &ProviderChoice) -> Option<LoginProviderDescriptor> {
    PROVIDER_CHOICE_LOGIN_PROVIDERS
        .iter()
        .find(|(candidate, _)| candidate == choice)
        .map(|(_, provider)| *provider)
}

#[allow(deprecated)]
pub fn choice_for_login_provider(provider: LoginProviderDescriptor) -> Option<ProviderChoice> {
    PROVIDER_CHOICE_LOGIN_PROVIDERS
        .iter()
        .find(|(_, candidate)| candidate.id == provider.id)
        .map(|(choice, _)| *choice)
}
