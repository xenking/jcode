use super::model_catalog_state::{
    load_persisted_model_catalog_store, model_catalog_cache_path, persist_scoped_model_catalog,
    system_time_from_unix_secs,
};
use std::collections::HashMap;

#[test]
fn refreshing_an_unchanged_catalog_does_not_rewrite_the_cache() {
    let _lock = crate::storage::lock_test_env();
    let home = tempfile::tempdir().unwrap();
    let _home = jcode_env::EnvVarGuard::set("JCODE_HOME", home.path());
    let file_name = "unchanged-catalog-persistence.json";
    let path = model_catalog_cache_path(file_name).unwrap();
    let model = "fixture-model".to_string();
    let limits = HashMap::from([(model.clone(), 128_000)]);
    let efforts = HashMap::from([(model.clone(), vec!["medium".into()])]);
    let tiers = HashMap::from([(model.clone(), vec!["priority".into()])]);
    let persist = |models: &[String], observed_at_unix_secs: u64| {
        persist_scoped_model_catalog(
            file_name,
            "oauth::account",
            models,
            &limits,
            &efforts,
            &tiers,
            system_time_from_unix_secs(observed_at_unix_secs),
        );
    };
    persist(std::slice::from_ref(&model), 1_000);
    let before = std::fs::read(&path).unwrap();
    persist(std::slice::from_ref(&model), 2_000);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "a new observed_at alone must not rewrite the cache"
    );

    let changed = vec!["future-model".to_string()];
    persist(&changed, 3_000);
    let store = load_persisted_model_catalog_store(file_name).unwrap();
    assert_eq!(store.scopes["oauth::account"].models, changed);
    assert_eq!(store.scopes["oauth::account"].observed_at_unix_secs, 3_000);
}
