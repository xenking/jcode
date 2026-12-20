use super::*;

#[test]
fn startup_toggle_persists_without_rewriting_declarations_and_rejects_stale_rows() {
    let _guard = crate::storage::lock_test_env();
    let old = jcode_env::var_os("JCODE_HOME");
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    crate::env::set_var("JCODE_HOME", home.path());
    let result = std::panic::catch_unwind(|| {
        let root = Some(project.path());
        let name = "startup-fixture";
        let file = project.path().join(".mcp.json");
        let source = r#"{"mcpServers":{"startup-fixture":{"command":"example","disabled":true,"args":["${EXAMPLE}"]}}}"#;
        std::fs::write(&file, source).unwrap();
        let cfg = || McpConfig::load_for_dir(root).servers.remove(name).unwrap();
        let fingerprint = fingerprint_config(&cfg());
        assert!(!cfg().is_enabled());
        assert!(McpConfig::set_server_enabled(root, name, "old", true).is_err());
        assert!(!cfg().is_enabled());
        McpConfig::set_server_enabled(root, name, &fingerprint, true).unwrap();
        assert!(cfg().is_enabled());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), source);
        McpConfig::set_server_enabled(root, name, &fingerprint, false).unwrap();
        assert!(!cfg().is_enabled());
    });
    if let Some(old) = old {
        crate::env::set_var("JCODE_HOME", old);
    } else {
        crate::env::remove_var("JCODE_HOME");
    }
    result.unwrap();
}
