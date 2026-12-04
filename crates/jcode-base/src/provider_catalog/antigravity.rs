//! Endpoint-scoped warm catalog for Antigravity.

use anyhow::Result;
use chrono::Utc;
pub use jcode_provider_antigravity::CatalogModel;
use jcode_provider_antigravity::{CatalogSnapshot, PersistedCatalog};

/// Path of the persisted warm-catalog cache shared by the runtime crate and
/// base's `/usage` report.
pub fn persisted_catalog_path() -> Result<std::path::PathBuf> {
    Ok(crate::storage::app_config_dir()?.join("antigravity_models_cache.json"))
}

/// Load the persisted warm catalog, if present, non-empty, and fetched from
/// the currently resolved Cloud Code endpoint. A catalog cached from a
/// different endpoint (e.g. after an endpoint default change or a new
/// `JCODE_ANTIGRAVITY_ENDPOINT`) is discarded rather than served stale: the
/// set of models an endpoint serves is endpoint-specific, so reusing it could
/// offer a model id the current endpoint cannot actually serve.
pub fn load_persisted_catalog() -> Option<PersistedCatalog> {
    let path = persisted_catalog_path().ok()?;
    crate::storage::read_json(&path)
        .ok()
        .filter(|catalog: &PersistedCatalog| {
            !catalog.models.is_empty()
                && jcode_provider_antigravity::catalog_matches_current_endpoint(catalog)
        })
}

// Keep field order and omission rules identical to PersistedCatalog.
#[derive(serde::Serialize)]
struct PersistedCatalogRef<'a> {
    models: &'a [CatalogModel],
    fetched_at_rfc3339: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_model_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    endpoint: Option<String>,
}

/// Persist the warm catalog so later processes skip the cold fetch.
pub fn persist_catalog(snapshot: &CatalogSnapshot) {
    if snapshot.models.is_empty() {
        return;
    }
    let Ok(path) = persisted_catalog_path() else {
        return;
    };
    let payload = PersistedCatalogRef {
        models: &snapshot.models,
        fetched_at_rfc3339: Utc::now().to_rfc3339(),
        default_model_id: snapshot.default_model_id.as_deref(),
        endpoint: Some(jcode_provider_antigravity::antigravity_endpoint()),
    };
    if let Err(error) = crate::storage::write_json(&path, &payload) {
        crate::logging::warn(&format!(
            "Failed to persist Antigravity model catalog {}: {}",
            path.display(),
            error
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrowed_catalog_matches_legacy_bytes() {
        let model: CatalogModel = serde_json::from_value(serde_json::json!({
            "id": "arbitrary-future-model-2099",
            "display_name": "Future 模型",
            "recommended": true,
            "available": true,
            "remaining_fraction_milli": 731
        }))
        .unwrap();
        for models in [vec![], vec![model]] {
            for default_model_id in [None, Some("arbitrary-future-model-2099".to_owned())] {
                for endpoint in [None, Some("https://future.example/模型".to_owned())] {
                    let legacy = PersistedCatalog {
                        models: models.clone(),
                        fetched_at_rfc3339: "2026-11-16T06:17:27.222+00:00".to_owned(),
                        default_model_id: default_model_id.clone(),
                        endpoint,
                    };
                    let borrowed = PersistedCatalogRef {
                        models: &legacy.models,
                        fetched_at_rfc3339: legacy.fetched_at_rfc3339.clone(),
                        default_model_id: legacy.default_model_id.as_deref(),
                        endpoint: legacy.endpoint.clone(),
                    };
                    assert_eq!(
                        serde_json::to_vec(&borrowed).unwrap(),
                        serde_json::to_vec(&legacy).unwrap()
                    );
                    assert_eq!(
                        serde_json::to_vec_pretty(&borrowed).unwrap(),
                        serde_json::to_vec_pretty(&legacy).unwrap()
                    );
                }
            }
        }
    }
}
