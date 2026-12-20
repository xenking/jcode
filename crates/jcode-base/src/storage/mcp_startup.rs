//! Project-scoped overrides for automatic MCP startup. Keep expanded server
//! arguments, credentials and third-party configuration files out of storage.
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

fn choice_path(home: &Path, project: Option<&Path>, name: &str) -> PathBuf {
    let mut key = Sha256::new();
    if let Some(root) = project {
        key.update(root.as_os_str().as_encoded_bytes());
    }
    key.update([0]);
    key.update(name.as_bytes());
    home.join("mcp-startup")
        .join(format!("{:x}.json", key.finalize()))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StartupChoice {
    fingerprint: String,
    enabled: bool,
}

pub(crate) fn read(
    home: &Path,
    project: Option<&Path>,
    name: &str,
    fingerprint: &str,
) -> Option<bool> {
    match load(&choice_path(home, project, name)) {
        Ok(Some(choice)) => (choice.fingerprint == fingerprint).then_some(choice.enabled),
        Ok(None) => None,
        Err(error) => {
            // A damaged override could have disabled an otherwise enabled server.
            crate::logging::warn(&format!(
                "MCP server {name} disabled until startup preference is repaired: {error}"
            ));
            Some(false)
        }
    }
}

fn load(path: &Path) -> anyhow::Result<Option<StartupChoice>> {
    match std::fs::read(path) {
        Ok(json) => Ok(Some(serde_json::from_slice(&json)?)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn save(
    home: &Path,
    project: Option<&Path>,
    name: &str,
    fingerprint: &str,
    enabled: Option<bool>,
) -> anyhow::Result<()> {
    let path = choice_path(home, project, name);
    let Some(enabled) = enabled else {
        // Returning to the declared setting restores future edits to it.
        return match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        };
    };
    super::ensure_dir(&home.join("mcp-startup"))?;
    super::write_json_secret(
        &path,
        &StartupChoice {
            fingerprint: fingerprint.to_owned(),
            enabled,
        },
    )?;
    Ok(())
}

#[cfg(test)]
#[test]
fn damaged_override_blocks_startup_until_repaired() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path();
    assert_eq!(read(home, None, "docs", "v1"), None);
    save(home, None, "docs", "v1", Some(false))?;
    std::fs::write(choice_path(home, None, "docs"), b"{")?;
    assert_eq!(read(home, None, "docs", "v1"), Some(false));
    save(home, None, "docs", "v1", None)?;
    assert_eq!(read(home, None, "docs", "v1"), None);
    Ok(())
}

#[cfg(test)]
#[test]
fn startup_choices_are_scoped_to_project_name_and_launch_config() {
    let home = tempfile::tempdir().unwrap();
    let a = Some(Path::new("/a"));
    let b = Some(Path::new("/b"));
    let path = choice_path(home.path(), a, "../demo");
    assert_eq!(path.parent().unwrap(), home.path().join("mcp-startup"));
    save(home.path(), a, "../demo", "one", Some(true)).unwrap();
    assert_eq!(read(home.path(), a, "../demo", "one"), Some(true));
    assert_eq!(read(home.path(), b, "../demo", "one"), None);
    assert_eq!(read(home.path(), a, "other", "one"), None);
    assert_eq!(read(home.path(), a, "../demo", "new"), None);
    save(home.path(), a, "../demo", "one", None).unwrap();
    assert!(!path.exists());
}
