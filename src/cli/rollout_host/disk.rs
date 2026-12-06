use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

// Rollout may build a revision older than this admission policy.
pub(super) const ADMISSION: &str = include_str!("../../../scripts/build-admission.py");

/// The Cargo target for one checkout: `<jcode home>/shared-build/checkouts/<sha256 of its real path>/target`.
///
/// Cargo keys workspace crates by workspace-relative path and trusts mtimes,
/// so a target shared by two checkouts can link one checkout's stale crate
/// into the other's binary. Dry-run resolves this before the worktrees exist.
pub(super) fn checkout_target_dir(jcode_home: &Path, checkout: &Path) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};

    let root = real_path(checkout)
        .with_context(|| format!("resolve checkout path {}", checkout.display()))?;
    let namespace = Sha256::digest(root.as_os_str().as_encoded_bytes());
    Ok(jcode_home.join(format!("shared-build/checkouts/{namespace:x}/target")))
}

/// Canonical path, resolving the deepest existing ancestor when the leaf is absent.
fn real_path(path: &Path) -> std::io::Result<PathBuf> {
    match path.canonicalize() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match path.parent().zip(path.file_name()) {
                Some((parent, name)) => Ok(real_path(parent)?.join(name)),
                None => Err(error),
            }
        }
        result => result,
    }
}

pub(super) fn admit(owner: &str, kind: &str) -> Command {
    // Sequencing tests must not consult or change the machine's admission state.
    #[cfg(test)]
    let (program, args) = (
        "sh",
        &[
            "-c",
            r#"while [ "$1" != -- ]; do shift; done; shift; exec "$@""#,
            "admission-stub",
        ][..],
    );
    #[cfg(not(test))]
    let (program, args) = ("python3", &["-c", ADMISSION][..]);
    let mut command = Command::new(program);
    command.args(args).args(["--owner", owner, "--kind", kind]);
    command
}

pub(super) fn free_gib(path: &Path) -> Result<u64> {
    let df = Command::new("df").arg("-Pk").arg(path).output()?;
    ensure!(df.status.success(), "df failed for {}", path.display());
    let free_kib: u64 = String::from_utf8_lossy(&df.stdout)
        .lines()
        .nth(1)
        .and_then(|line| line.split_whitespace().nth(3))
        .with_context(|| format!("could not read free space at {}", path.display()))?
        .parse()
        .context("invalid free space from df")?;
    Ok(free_kib / 1024 / 1024)
}

pub(super) fn reclaim(minimum_gib: u64, home: &Path, target: &Path) -> Result<()> {
    let status = Command::new("python3")
        .args(["-c", ADMISSION, "--reclaim", "--apply", "--need-free-gib"])
        .arg(minimum_gib.to_string())
        .arg("--path")
        .arg(home)
        .arg("--path")
        .arg(target)
        .stdin(Stdio::null())
        .status()
        .context("could not start disk reclaim")?;
    ensure!(status.success(), "disk reclaim exited with {status}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_targets_follow_the_real_path_and_differ_per_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap().join("wt");
        std::fs::create_dir(&real).unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let home = Path::new("/jcode-home");

        // The worktrees do not exist yet, as in a dry run.
        let cli = checkout_target_dir(home, &alias.join("jcode")).unwrap();
        let desktop = checkout_target_dir(home, &real.join("jcode-desktop")).unwrap();
        assert_eq!(cli, checkout_target_dir(home, &real.join("jcode")).unwrap());
        assert_ne!(cli, desktop);

        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(real.join("jcode").as_os_str().as_encoded_bytes());
        let expected = format!("/jcode-home/shared-build/checkouts/{digest:x}/target");
        assert_eq!(cli, PathBuf::from(expected));
    }
}
