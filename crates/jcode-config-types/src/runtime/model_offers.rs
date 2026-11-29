use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ModelsConfig {
    allowed: BTreeMap<String, Vec<String>>,
}

impl ModelsConfig {
    pub fn is_empty(&self) -> bool {
        self.allowed.values().all(Vec::is_empty)
    }

    pub fn allows(&self, provider: &str, model: &str) -> bool {
        self.allowed
            .get(provider)
            .is_none_or(|ids| ids.is_empty() || ids.iter().any(|id| id == model))
    }

    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.allowed
            .iter()
            .flat_map(|(provider, ids)| ids.iter().map(move |id| (provider.as_str(), id.as_str())))
    }

    pub fn deserialize_tolerantly<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Input {
            Valid(ModelsConfig),
            Invalid(serde::de::IgnoredAny),
        }
        Ok(match Input::deserialize(deserializer)? {
            Input::Valid(models) => models,
            Input::Invalid(_) => Self::default(),
        })
    }
}
