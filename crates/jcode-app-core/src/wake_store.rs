use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

/// Content and presentation metadata for a server-initiated turn.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct WakeInput {
    pub(crate) message: String,
    pub(crate) images: Vec<(String, String)>,
    pub(crate) system_reminder: Option<String>,
    #[serde(flatten, with = "jcode_session_types::stored_display_role_wire")]
    pub(crate) display_role: Option<crate::session::StoredDisplayRole>,
    pub(crate) status_detail: Option<String>,
    /// Typed outcome of a worker report wake. Absent for every other wake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) report: Option<crate::bus::WorkerReportMeta>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct DeferredWake {
    pub(crate) session_id: String,
    pub(crate) input: WakeInput,
}

impl DeferredWake {
    pub(crate) fn persist(&self, id: &str) -> Result<PathBuf> {
        let _delivery = crate::turn_activity::global().admit_queue_delivery(&self.session_id)?;
        let path = wake_path(id)?;
        crate::storage::write_json_secret_sidecar(&path, self)?;
        Ok(path)
    }
}

pub(crate) fn persist_decision(
    session_id: &str,
    request_id: &str,
    record: &crate::protocol::AskRecord,
) -> Result<String> {
    let id = crate::id::new_id("decision");
    DeferredWake {
        session_id: session_id.to_owned(),
        input: WakeInput {
            message: format!(
                "[Open decision card {request_id} answered]\n{}",
                record.model_text()
            ),
            images: Vec::new(),
            system_reminder: None,
            display_role: Some(crate::session::StoredDisplayRole::AutomaticWake(
                jcode_session_types::WakeKind::DecisionAnswered.into(),
            )),
            status_detail: Some("Open decision answered".into()),
            report: None,
        },
    }
    .persist(&id)?;
    Ok(id)
}

pub(crate) fn wake_path(id: &str) -> Result<PathBuf> {
    anyhow::ensure!(
        id.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')),
        "invalid wake identifier"
    );
    Ok(directory()?.join(format!("{id}.json")))
}

pub(crate) fn directory() -> Result<PathBuf> {
    Ok(crate::storage::jcode_dir()?.join("deferred-wakes"))
}

pub(crate) fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wake persisted before upgrade has no `report`. After a rollout the
    /// new daemon must still read it, or its queued report is lost.
    #[test]
    fn wake_written_before_typed_reports_still_loads() {
        let old = r#"{"session_id":"owner","input":{"message":"Agent fox finished their work and is ready for more.","images":[],"system_reminder":null,"display_role":"system","status_detail":null}}"#;
        let wake: DeferredWake = serde_json::from_str(old).expect("old wake file");
        assert!(wake.input.report.is_none());
        // Without a report the file is byte-compatible with the old shape, so
        // a rollback daemon reads what this one wrote.
        assert!(!serde_json::to_string(&wake).unwrap().contains("report"));
        let again: DeferredWake =
            serde_json::from_str(&serde_json::to_string(&wake).unwrap()).unwrap();
        assert_eq!(again.input.message, wake.input.message);
    }
}
