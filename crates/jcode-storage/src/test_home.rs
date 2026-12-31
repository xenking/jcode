//! Process-wide test home, so no test build resolves the developer's `~/.jcode`.

use std::path::Path;
use std::sync::OnceLock;

/// One home per test process, created on first use.
///
/// Test builds must not touch the developer's `~/.jcode`: a full suite used to
/// write hundreds of session files there, which Desktop then listed as phantom
/// sessions. Isolation is the default rather than per-test opt-in, because
/// forgetting one `JCODE_HOME` guard was all it took.
pub fn isolated_test_home() -> &'static Path {
    static HOME: OnceLock<std::path::PathBuf> = OnceLock::new();
    HOME.get_or_init(|| isolated_test_dir("jcode-test-home"))
}

/// One runtime dir per test process, the counterpart of [`isolated_test_home`].
///
/// `runtime_dir()` is the per-user Darwin temp dir (or `$XDG_RUNTIME_DIR`),
/// shared with the real daemon's sockets. A test that forgot `JCODE_RUNTIME_DIR`
/// used to leave hundreds of ledger and state files there. The name is short:
/// unix socket paths under it must stay below the 104-byte macOS limit.
pub fn isolated_test_runtime_dir() -> &'static Path {
    static RUNTIME: OnceLock<std::path::PathBuf> = OnceLock::new();
    RUNTIME.get_or_init(|| isolated_test_dir(RUNTIME_PREFIX))
}

const RUNTIME_PREFIX: &str = "jcode-test-rt";

fn isolated_test_dir(prefix: &str) -> std::path::PathBuf {
    #[cfg(unix)]
    let real = jcode_sys::passwd_home_dir(jcode_sys::getuid()).map(|home| home.join(".jcode"));
    #[cfg(not(unix))]
    let real = jcode_env::home_dir().map(|home| home.join(".jcode"));
    // `TMPDIR` is often redirected into the developer's home (jcode's own
    // runs point it at `~/.jcode/scratch`), which would put the "isolated"
    // home right back inside the real one. Only accept a base that is not.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut bases = vec![std::env::temp_dir()];
    #[cfg(unix)]
    bases.push(std::path::PathBuf::from("/tmp"));
    let mut last_error = String::new();
    for base in bases {
        if real.as_ref().is_some_and(|real| base.starts_with(real)) {
            continue;
        }
        // `/tmp` is a symlink to `/private/tmp` on macOS, and the cloud
        // environment loader denies any symlink component on the way to a
        // private file. Return the resolved path so nothing below the temp
        // home looks like a symlink.
        let base = base.canonicalize().unwrap_or(base);
        let dir = base.join(format!("{prefix}-{:016x}", rand::random::<u64>()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            // Leave room for the MCP socket name under the Darwin sun_path limit.
            if prefix == RUNTIME_PREFIX && dir.as_os_str().len() > 50 {
                continue;
            }
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => return dir.canonicalize().unwrap_or(dir),
            Err(error) => last_error = format!("{}: {error}", dir.display()),
        }
    }
    panic!(
        "no temporary directory outside the real jcode home is available for test isolation ({last_error})"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The runtime dir is shared with the real daemon's sockets and the keepalive
    /// ledger; a test with no `JCODE_RUNTIME_DIR` must never resolve to it.
    #[test]
    fn unset_runtime_override_resolves_to_the_isolated_dir() {
        let _lock = crate::test_jcode_home_lock();
        let _unset = jcode_env::EnvVarGuard::remove("JCODE_RUNTIME_DIR");
        let (runtime, user) = (crate::runtime_dir(), crate::user_runtime_dir());
        assert_eq!(runtime, isolated_test_runtime_dir());
        assert_eq!(user, isolated_test_runtime_dir());
        assert_ne!(runtime, isolated_test_home());
        assert!(runtime.is_dir());
        #[cfg(unix)]
        assert!(
            runtime
                .join("jcode-mcp-v1/12345678901234567890123456789012.sock")
                .as_os_str()
                .len()
                < 104
        );
    }
}
