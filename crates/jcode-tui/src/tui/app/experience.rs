use std::sync::mpsc;

pub(super) const INVITE: &str = "How are you liking Jcode?\nSay “Use the feedback tool” and tell me what worked or what got in your way. Add a rating out of 5 if you like.\nYour feedback goes to the maintainers of your configured Jcode gateway with your account. Please leave out private details.";

#[derive(Default)]
pub(super) struct Survey {
    pending: Option<mpsc::Receiver<String>>,
}

// Local dogfood override: a manually created file records the first three
// distinct sessions to reach prompt three. Never create it for ordinary users.
fn claim_preview(path: &std::path::Path, session: &str) -> std::io::Result<bool> {
    use std::io::{Read, Write};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .open(path)?;
    file.lock()?;
    let mut seen = String::new();
    (&file).take(4096).read_to_string(&mut seen)?;
    if seen.lines().count() >= 3 || seen.lines().any(|id| id == session) {
        return Ok(false);
    }
    writeln!(file, "{session}")?;
    Ok(true)
}

fn claim_local_preview(session: &str) -> bool {
    let dir = match crate::storage::jcode_dir() {
        Ok(dir) => dir,
        Err(error) => {
            crate::logging::debug(&format!("Cannot locate feedback preview: {error}"));
            return false;
        }
    };
    match claim_preview(&dir.join("feedback-preview"), session) {
        Ok(claimed) => claimed,
        // Most users have not opted in to the local override.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            crate::logging::debug(&format!("Cannot claim feedback preview: {error}"));
            false
        }
    }
}

pub(super) fn feedback_gateway_configured() -> bool {
    use crate::serverless_client::{SERVERLESS_RUNTIME_ENV, SERVERLESS_URL_ENV};

    jcode_env::var(SERVERLESS_RUNTIME_ENV).is_ok_and(|runtime| runtime == "serverless")
        && jcode_env::var(SERVERLESS_URL_ENV).is_ok_and(|raw| {
            url::Url::parse(raw.trim()).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
            })
        })
}

impl Survey {
    pub(super) fn request(&mut self, session: String) {
        if self.pending.is_some() || !feedback_gateway_configured() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        tokio::spawn(async move {
            let preview_session = session.clone();
            let preview =
                tokio::task::spawn_blocking(move || claim_local_preview(&preview_session))
                    .await
                    .unwrap_or_else(|error| {
                        crate::logging::debug(&format!("Feedback preview task failed: {error}"));
                        false
                    });
            let invited = preview
                || crate::serverless_client::claim_feedback_invitation(&session)
                    .await
                    .unwrap_or_else(|_| {
                        crate::logging::debug("Could not claim a feedback invitation");
                        false
                    });
            if invited && tx.send(session).is_err() {
                crate::logging::debug("Feedback invitation receiver has closed");
            }
        });
    }

    pub(super) fn take_invitation(&mut self) -> Option<String> {
        let invitation = match self.pending.as_ref()?.try_recv() {
            Ok(session) => Some(session),
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
        self.pending = None;
        invitation
    }
}

#[test]
fn feedback_preview_is_local_opt_in_and_expires() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("feedback-preview");
    assert!(claim_preview(&file, "a").is_err());
    std::fs::write(&file, "")?;
    for id in ["a", "b", "c"] {
        assert!(claim_preview(&file, id)?);
        assert!(!claim_preview(&file, id)?);
    }
    assert!(!claim_preview(&file, "d")?);
    Ok(())
}
