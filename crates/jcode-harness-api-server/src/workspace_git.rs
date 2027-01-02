//! File rules shared by the session bridge and native local checkouts.
//! Git processes use a clean environment. Carry over file paths and conversion settings,
//! never global hooks, credential helpers, filters or external diff commands.
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeMap, fs::File, path::PathBuf, process::Command};

pub struct FileRules {
    excludes: PathBuf,
    attributes: PathBuf,
    conversions: BTreeMap<String, String>,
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
            conversions: BTreeMap::new(),
        };
        // Resolve ordinary includes from the user's config outside any
        // checkout. Only read specific file rules, never Git programs.
        // Git's path parser rejects implicit booleans. Keep the distinction
        // between a bare key (true) and key = (false) in conversion settings.
        let read = |args: &[&str]| -> Result<String> {
            let output = Command::new("/usr/bin/git")
                .current_dir("/")
                .env_clear()
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", &xdg)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["config", "--includes", "--null"])
                .args(args)
                .output()?;
            ensure!(
                matches!(output.status.code(), Some(0 | 1)) && output.stderr.is_empty(),
                "Cannot read Git file rules"
            );
            Ok(String::from_utf8(output.stdout)?)
        };
        let paths = read(&[
            "--path",
            "--get-regexp",
            r"^core\.(excludesfile|attributesfile)$",
        ])?;
        for entry in paths.split_terminator('\0') {
            let (key, path) = entry.split_once('\n').context("Missing Git file path")?;
            ensure!(!path.is_empty(), "Expected a Git file path");
            match key {
                "core.excludesfile" => rules.excludes = path.into(),
                "core.attributesfile" => rules.attributes = path.into(),
                _ => anyhow::bail!("Unexpected Git file rule"),
            }
        }
        let conversions = read(&["--get-regexp", r"^core\.(autocrlf|eol|safecrlf|filemode)$"])?;
        for entry in conversions.split_terminator('\0') {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
            rules.conversion(key, value)?;
        }
        Ok(rules)
    }

    fn conversion(&mut self, key: &str, value: &str) -> Result<()> {
        let value = if value.is_empty() { "false" } else { value }.to_ascii_lowercase();
        let valid = match (key, value.as_str()) {
            ("core.autocrlf", "input") | ("core.safecrlf", "warn") => true,
            ("core.eol", "crlf" | "lf" | "native") => true,
            ("core.autocrlf" | "core.safecrlf" | "core.filemode", v) => matches!(
                v,
                "true" | "false" | "yes" | "no" | "on" | "off" | "1" | "0"
            ),
            _ => false,
        };
        ensure!(valid, "Unsupported Git conversion setting for {key}");
        self.conversions.insert(key.into(), value);
        Ok(())
    }

    /// Local Git already reads these keys. Do not override them with global values.
    pub fn prefer_checkout(&mut self, key: &str) {
        self.conversions.remove(key);
    }

    /// The session bridge runs Git with a temporary admin directory. Read
    /// the pinned checkout's conversion keys without resolving its includes.
    pub(crate) fn read_checkout(&mut self, config: File, staging: bool) -> Result<()> {
        let output = Command::new("/usr/bin/git")
            .current_dir("/")
            .env_clear()
            .stdin(config)
            .args([
                "config", "--file", "-", "--no-includes", "--null", "--get-regexp",
                r"^(core\.(attributesfile|autocrlf|eol|safecrlf|filemode)|extensions\.worktreeconfig|include(if\..*)?\.path)$",
            ])
            .output()?;
        ensure!(
            matches!(output.status.code(), Some(0 | 1)) && output.stderr.is_empty(),
            "Cannot read checkout file rules"
        );
        for entry in std::str::from_utf8(&output.stdout)?.split_terminator('\0') {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
            if matches!(key, "core.attributesfile" | "extensions.worktreeconfig")
                || key.starts_with("include")
            {
                ensure!(
                    !staging,
                    "Custom Git attributes or includes. Stage this file with Git in your terminal."
                );
            } else {
                self.conversion(key, value)?;
            }
        }
        Ok(())
    }

    pub fn apply(&self, command: &mut Command) -> Result<()> {
        for (key, value) in &self.conversions {
            command.arg("-c").arg(format!("{key}={value}"));
        }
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
