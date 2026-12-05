use super::pricing::{cheapness_for_route, openrouter_pricing_from_model_pricing};
use super::{
    ModelRoute, RouteCostConfidence, RouteCostSource, is_listable_model_name, provider_for_model,
};
use std::collections::BTreeSet;

pub fn openrouter_catalog_model_id(model: &str) -> Option<String> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return None;
    }

    match provider_for_model(trimmed) {
        Some("claude") => Some(format!("anthropic/{}", trimmed)),
        Some("openai") => Some(format!("openai/{}", trimmed)),
        Some("openrouter") => Some(trimmed.to_string()),
        _ => None,
    }
}

pub fn listable_model_names_from_routes(routes: &[ModelRoute]) -> Vec<String> {
    let mut models = Vec::new();
    let mut seen = BTreeSet::new();
    for route in routes {
        if is_listable_model_name(&route.model) && seen.insert(route.model.clone()) {
            models.push(route.model.clone());
        }
    }
    models
}

pub fn build_anthropic_oauth_route(
    model: &str,
    available: bool,
    detail: impl Into<String>,
) -> ModelRoute {
    ModelRoute {
        speed_options: Vec::new(),
        reasoning_efforts: None,
        model: model.to_string(),
        provider: "Anthropic".to_string(),
        api_method: "claude-oauth".to_string(),
        available,
        detail: detail.into(),
        usage: None,
        cheapness: cheapness_for_route(model, "Anthropic", "claude-oauth"),
        account: None,
        icon: None,
    }
}

pub fn build_openai_oauth_route(
    model: &str,
    available: bool,
    detail: impl Into<String>,
) -> ModelRoute {
    build_openai_route(model, "openai-oauth", available, detail)
}

pub fn build_openai_api_key_route(
    model: &str,
    available: bool,
    detail: impl Into<String>,
) -> ModelRoute {
    build_openai_route(model, "openai-api-key", available, detail)
}

pub fn build_chatgpt_web_route() -> ModelRoute {
    ModelRoute {
        speed_options: Vec::new(),
        reasoning_efforts: None,
        model: super::CHATGPT_WEB_MODEL.to_string(),
        provider: "OpenAI".to_string(),
        api_method: "chatgpt-web".to_string(),
        available: true,
        detail: "logged-in Firefox ChatGPT session".to_string(),
        usage: None,
        cheapness: None,
        account: None,
        icon: None,
    }
}

fn build_openai_route(
    model: &str,
    api_method: &str,
    available: bool,
    detail: impl Into<String>,
) -> ModelRoute {
    ModelRoute {
        speed_options: Vec::new(),
        reasoning_efforts: None,
        model: model.to_string(),
        provider: "OpenAI".to_string(),
        api_method: api_method.to_string(),
        available,
        detail: detail.into(),
        usage: None,
        cheapness: cheapness_for_route(model, "OpenAI", api_method),
        account: None,
        icon: None,
    }
}

pub fn build_copilot_route(model: &str, available: bool, detail: impl Into<String>) -> ModelRoute {
    ModelRoute {
        speed_options: Vec::new(),
        reasoning_efforts: None,
        model: model.to_string(),
        provider: "Copilot".to_string(),
        api_method: "copilot".to_string(),
        available,
        detail: detail.into(),
        usage: None,
        cheapness: cheapness_for_route(model, "Copilot", "copilot"),
        account: None,
        icon: None,
    }
}

pub fn build_openrouter_auto_route(
    model: &str,
    available: bool,
    auto_detail: impl Into<String>,
) -> ModelRoute {
    ModelRoute {
        speed_options: Vec::new(),
        reasoning_efforts: None,
        model: model.to_string(),
        provider: "auto".to_string(),
        api_method: "openrouter".to_string(),
        available,
        detail: auto_detail.into(),
        usage: None,
        cheapness: cheapness_for_route(model, "auto", "openrouter"),
        account: None,
        icon: None,
    }
}

pub fn build_openrouter_endpoint_route(
    model: &str,
    endpoint: &crate::provider::openrouter::EndpointInfo,
    available: bool,
    age_suffix: Option<&str>,
) -> ModelRoute {
    let mut detail = endpoint.detail_string();
    if let Some(age_suffix) = age_suffix.map(str::trim).filter(|value| !value.is_empty()) {
        if !detail.is_empty() {
            detail = format!("{}, {}", detail, age_suffix);
        } else {
            detail = age_suffix.to_string();
        }
    }

    ModelRoute {
        speed_options: Vec::new(),
        reasoning_efforts: None,
        model: model.to_string(),
        provider: endpoint.provider_name.clone(),
        api_method: "openrouter".to_string(),
        available,
        detail,
        usage: None,
        cheapness: openrouter_pricing_from_model_pricing(
            &endpoint.pricing,
            RouteCostSource::OpenRouterEndpoint,
            RouteCostConfidence::High,
            Some(format!(
                "OpenRouter endpoint pricing for {}",
                endpoint.provider_name
            )),
        ),
        account: None,
        icon: None,
    }
}

pub fn build_openrouter_fallback_provider_route(
    display_model: &str,
    catalog_model: &str,
    provider: &str,
) -> ModelRoute {
    ModelRoute {
        speed_options: Vec::new(),
        reasoning_efforts: None,
        model: display_model.to_string(),
        provider: provider.to_string(),
        api_method: "openrouter".to_string(),
        available: true,
        detail: String::new(),
        usage: None,
        cheapness: cheapness_for_route(catalog_model, provider, "openrouter"),
        account: None,
        icon: None,
    }
}
