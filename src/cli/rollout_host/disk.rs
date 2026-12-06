use anyhow::{Context, Result, ensure};
use std::path::Path;
use std::process::{Command, Stdio};

// Rollout may build a revision older than this admission policy.
pub(super) const ADMISSION: &str = include_str!("../../../scripts/build-admission.py");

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
