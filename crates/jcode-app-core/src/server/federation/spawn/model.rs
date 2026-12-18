//! Which model a remote worker runs on W.
//!
//! This is the one function the routes PR replaces. It has a typed input and
//! never falls back silently: a requested model W cannot serve is refused
//! with the list W would pick from.

use jcode_federation_types::spawn::SpawnRefusalKind;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ModelRequest {
    pub requested: Option<String>,
    pub offered: Vec<String>,
    pub default: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelChoice {
    pub model: String,
    pub offered: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModelRefusal {
    Unavailable {
        requested: Option<String>,
        offered: Vec<String>,
    },
}

impl ModelRefusal {
    pub(crate) fn into_detail(self) -> (SpawnRefusalKind, String, Vec<String>) {
        match self {
            Self::Unavailable { requested, offered } => {
                let list = if offered.is_empty() {
                    "none".to_string()
                } else {
                    offered.join(", ")
                };
                let detail = match requested {
                    Some(requested) => {
                        format!("cannot serve model {requested:?}. It offers: {list}.")
                    }
                    None => format!("has no model to serve. It offers: {list}."),
                };
                (SpawnRefusalKind::ModelUnavailable, detail, offered)
            }
        }
    }
}

pub(crate) fn select(input: ModelRequest) -> Result<ModelChoice, ModelRefusal> {
    let mut offered: Vec<String> = Vec::new();
    for model in input
        .offered
        .iter()
        .chain(input.default.iter())
        .map(|model| model.trim())
        .filter(|model| !model.is_empty())
    {
        if !offered.iter().any(|known| known == model) {
            offered.push(model.to_string());
        }
    }
    if let Some(requested) = input
        .requested
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        return if offered.iter().any(|known| known == requested) {
            Ok(ModelChoice {
                model: requested.to_string(),
                offered,
            })
        } else {
            Err(ModelRefusal::Unavailable {
                requested: Some(requested.to_string()),
                offered,
            })
        };
    }
    let model = input
        .default
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
        .or_else(|| offered.first().cloned());
    match model {
        Some(model) => Ok(ModelChoice { model, offered }),
        None => Err(ModelRefusal::Unavailable {
            requested: None,
            offered,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requested_model_outside_w_offers_is_refused_with_the_list() {
        let request = ModelRequest {
            requested: Some("claude-x".into()),
            offered: vec!["fake-model".into(), "other-model".into()],
            default: Some("fake-model".into()),
        };
        let refusal = select(request).unwrap_err().into_detail();
        assert_eq!(refusal.0, SpawnRefusalKind::ModelUnavailable);
        assert!(refusal.1.contains("claude-x"), "{}", refusal.1);
        assert!(
            refusal.1.contains("fake-model, other-model"),
            "{}",
            refusal.1
        );
        assert_eq!(refusal.2, vec!["fake-model", "other-model"]);
    }

    #[test]
    fn absent_request_uses_w_default_and_offered_request_is_served() {
        let default = select(ModelRequest {
            requested: None,
            offered: vec!["other".into(), "fake-model".into()],
            default: Some("fake-model".into()),
        })
        .unwrap();
        assert_eq!(default.model, "fake-model");
        let chosen = select(ModelRequest {
            requested: Some("other".into()),
            offered: vec!["fake-model".into(), "other".into()],
            default: Some("fake-model".into()),
        })
        .unwrap();
        assert_eq!(chosen.model, "other");
    }
}
