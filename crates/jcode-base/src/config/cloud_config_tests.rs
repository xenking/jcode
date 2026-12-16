use super::Config;

#[test]
fn cloud_access_defaults_and_overrides() {
    let defaults: Config = toml::from_str("").unwrap();
    assert_eq!(defaults.cloud.local_access_seconds, 86400);
    for seconds in [0, 900, 172800] {
        let config: Config =
            toml::from_str(&format!("[cloud]\nlocal_access_seconds = {seconds}")).unwrap();
        assert_eq!(config.cloud.local_access_seconds, seconds);
    }
    assert!(toml::from_str::<Config>("[cloud]\nlocal_access_seconds = -1").is_err());
}
