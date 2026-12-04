//! Which paths inside a Git checkout are build output rather than source.
//!
//! Deleting build output is routine. Deleting anything else inside a checkout
//! can lose tracked files or uncommitted work. Without running Git, a path
//! counts as build output when one of its components is a conventional build
//! directory, or when the checkout's top-level `.gitignore` ignores it by a
//! plain name. Anything the simple reading cannot prove stays source.

use std::path::{Component, Path};

/// Directory names that hold generated output in common toolchains.
const BUILD_DIRECTORIES: &[&str] = &["target", "node_modules", "build", "dist", ".cache"];

pub(crate) fn is_build_output(root: &Path, target: &Path) -> bool {
    let Ok(relative) = target.strip_prefix(root) else {
        return false;
    };
    let names: Vec<&str> = relative
        .components()
        .map_while(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect();
    if names.is_empty() || names.len() != relative.components().count() {
        return false;
    }
    if names.iter().any(|name| BUILD_DIRECTORIES.contains(name)) {
        return true;
    }
    let ignore = std::fs::read_to_string(root.join(".gitignore")).unwrap_or_default();
    // Negations can re-include anything below, so they end the simple reading.
    if ignore
        .lines()
        .any(|line| line.trim_start().starts_with('!'))
    {
        return false;
    }
    ignore
        .lines()
        .filter_map(plain_pattern)
        .any(|(name, anchored)| {
            names
                .iter()
                .enumerate()
                .any(|(depth, part)| *part == name && (!anchored || depth == 0))
        })
}

/// A `.gitignore` line that names one file or directory, as `(name, anchored)`.
/// `/name` only matches at the top level. Globs and nested paths return None.
fn plain_pattern(line: &str) -> Option<(&str, bool)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let anchored = line.starts_with('/');
    let name = line.trim_start_matches('/').trim_end_matches('/');
    let plain = !name.is_empty()
        && !matches!(name, "." | "..")
        && !name.contains(['/', '*', '?', '[', '\\']);
    plain.then_some((name, anchored))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignored_and_conventional_directories_are_build_output() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join(".gitignore"),
            "# build\n/.sample-app-build/\nlogs\n*.tmp\nsrc/gen\n",
        )
        .unwrap();
        let output = |path: &str| is_build_output(root.path(), &root.path().join(path));
        assert!(output(".sample-app-build/selfhost"));
        assert!(output("crates/x/target"));
        assert!(output("packages/a/logs"));
        assert!(!output("src"));
        assert!(!output("src/gen"));
        assert!(!output("x.tmp"));
        assert!(!output("nested/.sample-app-build"));
        assert!(!is_build_output(root.path(), root.path()));
    }

    #[test]
    fn a_negation_makes_the_ignore_file_unreadable_here() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".gitignore"), "out/\n!out/keep\n").unwrap();
        assert!(!is_build_output(root.path(), &root.path().join("out")));
    }
}
