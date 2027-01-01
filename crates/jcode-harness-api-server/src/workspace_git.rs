//! File rules shared by the session bridge and native local checkouts.
//! Git processes use a clean environment. Carry over only file locations,
//! never global hooks, credential helpers, filters or external diff commands.
use anyhow::{Context, Result, ensure};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

pub struct FileRules {
    excludes: PathBuf,
    attributes: PathBuf,
}

impl FileRules {
    pub fn read() -> Result<Self> {
        let home = PathBuf::from(jcode_env::var_os("HOME").context("No home for Git file rules")?);
        let xdg = jcode_env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        let mut rules = Self {
            excludes: xdg.join("git/ignore"),
            attributes: xdg.join("git/attributes"),
        };
        // Read both XDG and ~/.gitconfig outside the workspace. Do not
        // consult includes that depend on checkout-controlled paths.
        let output = Command::new("/usr/bin/git")
            .current_dir("/")
            .env_clear()
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", xdg)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "config",
                "--no-includes",
                "--null",
                "--path",
                "--get-regexp",
                r"^core\.(excludesfile|attributesfile)$",
            ])
            .output()?;
        ensure!(
            matches!(output.status.code(), Some(0 | 1)) && output.stderr.is_empty(),
            "Cannot read Git file rules"
        );
        for entry in std::str::from_utf8(&output.stdout)?.split_terminator('\0') {
            let (key, path) = entry.split_once('\n').context("Missing Git file path")?;
            ensure!(
                Path::new(path).is_absolute(),
                "Expected an absolute Git file path"
            );
            match key {
                "core.excludesfile" => rules.excludes = path.into(),
                "core.attributesfile" => rules.attributes = path.into(),
                _ => unreachable!("Git keys are restricted by get-regexp"),
            }
        }
        Ok(rules)
    }

    pub fn apply(&self, command: &mut Command) -> Result<()> {
        for (key, path) in [
            ("core.excludesFile", &self.excludes),
            ("core.attributesFile", &self.attributes),
        ] {
            let path = path.to_str().context("Invalid Git file path")?;
            command.arg("-c").arg(format!("{key}={path}"));
        }
        Ok(())
    }
}

/// Never stage unfiltered bytes when a repository requires a clean driver.
/// The caller must use the same file rules for check-attr and the index write.
pub fn require_unfiltered(path: &str, attributes: &str) -> Result<()> {
    let mut fields = attributes.split_terminator('\0');
    ensure!(
        fields.next() == Some(path)
            && fields.next() == Some("filter")
            && matches!(fields.next(), Some("unspecified" | "unset"))
            && fields.next().is_none(),
        "This file uses a Git filter. Stage it with Git in your terminal."
    );
    Ok(())
}
