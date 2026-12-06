/// The source of a remote label in the status line.
pub enum RemoteMachine {
    Host(String),
    Serverless(String),
}

impl RemoteMachine {
    pub(super) fn detect() -> Option<Self> {
        ssh_remote_host()
            .map(Self::Host)
            .or_else(|| serverless_runtime_label().map(Self::Serverless))
    }

    pub(super) fn into_label(self) -> String {
        match self {
            Self::Host(label) | Self::Serverless(label) => label,
        }
    }
}

/// Unlike `App::is_remote`, this excludes ordinary local daemon clients.
pub(crate) fn ssh_remote_host() -> Option<String> {
    read_label_env("JCODE_SSH_REMOTE").filter(|host| !host.trim().is_empty())
}

fn read_label_env(name: &str) -> Option<String> {
    match jcode_env::var(name) {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            crate::logging::debug(&format!("Ignoring non-Unicode {name}"));
            None
        }
    }
}

/// Label shown in the overscroll status line when this session is backed by
/// a serverless runtime (e.g. `jcode --serverless`, `JCODE_SERVERLESS_RUNTIME`,
/// or a `jcode-runtime-*` socket).
fn serverless_runtime_label() -> Option<String> {
    if let Some(val) = read_label_env("JCODE_SERVERLESS_RUNTIME") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(if trimmed.to_ascii_lowercase().contains("serverless") {
                trimmed.to_string()
            } else {
                format!("serverless · {trimmed}")
            });
        }
    }

    let args: Vec<String> = std::env::args().collect();
    let has_serverless_flag = args.iter().any(|a| a == "--serverless");
    let socket_arg = args
        .iter()
        .position(|a| a == "--socket")
        .and_then(|i| args.get(i + 1))
        .cloned()
        .or_else(|| read_label_env("JCODE_SOCKET"));

    if let Some(sock) = socket_arg.as_deref() {
        let lower = sock.to_ascii_lowercase();
        if let Some(rest) = lower.split("jcode-runtime-").nth(1) {
            let name = rest.trim_end_matches(".sock").trim();
            if !name.is_empty() {
                return Some(format!("serverless · runtime-{name}"));
            }
            return Some("serverless".to_string());
        }
        if lower.contains("serverless") {
            return Some("serverless".to_string());
        }
    }

    if has_serverless_flag {
        return Some("serverless".to_string());
    }

    None
}
