use std::{env, fs, io};

pub(super) fn read() -> Option<String> {
    resolve(jcode_env::var("HOSTNAME"), || {
        fs::read_to_string("/etc/hostname")
    })
}

fn resolve(
    value: Result<String, env::VarError>,
    read_file: impl FnOnce() -> io::Result<String>,
) -> Option<String> {
    match value {
        Ok(name) if !name.trim().is_empty() => return Some(name),
        Err(error @ env::VarError::NotUnicode(_)) => {
            crate::logging::warn(&format!("Invalid worker HOSTNAME: {error}"));
        }
        _ => {}
    }
    match read_file() {
        Ok(name) => Some(name.trim().to_string()).filter(|name| !name.is_empty()),
        Err(error) => {
            crate::logging::debug(&format!("Worker hostname file unavailable: {error}"));
            None
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn malformed_worker_hostname_falls_back_to_hostname_file() {
        let malformed = std::env::VarError::NotUnicode(OsString::from_vec(vec![0xff]));
        let hostname = super::resolve(Err(malformed), || Ok("worker-host\n".into()));
        assert_eq!(hostname.as_deref(), Some("worker-host"));
    }
}
