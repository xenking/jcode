use anyhow::Result;
use jcode_agent_runtime::{SoftInterruptMessage, SoftInterruptSource};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSoftInterrupt {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<jcode_session_types::Attachment>,
    content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    images: Vec<(String, String)>,
    urgent: bool,
    source: PersistedSoftInterruptSource,
    #[serde(default)]
    after_yield: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    fifo_queue: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    system_reminder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_skill: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PersistedSoftInterruptSource {
    JarvisUser,
    User,
    System,
    BackgroundTask,
    AutomaticWake(jcode_session_types::WakeKind),
    FileActivity,
}

impl From<SoftInterruptSource> for PersistedSoftInterruptSource {
    fn from(value: SoftInterruptSource) -> Self {
        match value {
            SoftInterruptSource::User => Self::User,
            SoftInterruptSource::JarvisUser => Self::JarvisUser,
            SoftInterruptSource::System => Self::System,
            SoftInterruptSource::BackgroundTask => Self::BackgroundTask,
            SoftInterruptSource::AutomaticWake(kind) => Self::AutomaticWake(kind),
            SoftInterruptSource::FileActivity => Self::FileActivity,
        }
    }
}

impl From<PersistedSoftInterruptSource> for SoftInterruptSource {
    fn from(value: PersistedSoftInterruptSource) -> Self {
        match value {
            PersistedSoftInterruptSource::User => Self::User,
            PersistedSoftInterruptSource::JarvisUser => Self::JarvisUser,
            PersistedSoftInterruptSource::System => Self::System,
            PersistedSoftInterruptSource::BackgroundTask => Self::BackgroundTask,
            PersistedSoftInterruptSource::AutomaticWake(kind) => Self::AutomaticWake(kind),
            PersistedSoftInterruptSource::FileActivity => Self::FileActivity,
        }
    }
}

impl From<SoftInterruptMessage> for PersistedSoftInterrupt {
    fn from(value: SoftInterruptMessage) -> Self {
        Self {
            attachments: value.attachments,
            content: value.content,
            images: value.images,
            urgent: value.urgent,
            source: value.source.into(),
            after_yield: value.mode != jcode_agent_runtime::QueuedMessageMode::Steer,
            fifo_queue: matches!(
                value.mode,
                jcode_agent_runtime::QueuedMessageMode::Queue
                    | jcode_agent_runtime::QueuedMessageMode::InFlightQueue
            ),
            client_id: value.client_id,
            system_reminder: value.system_reminder,
            active_skill: value.active_skill,
        }
    }
}

impl From<PersistedSoftInterrupt> for SoftInterruptMessage {
    fn from(value: PersistedSoftInterrupt) -> Self {
        Self {
            attachments: value.attachments,
            content: value.content,
            images: value.images,
            urgent: value.urgent,
            source: value.source.into(),
            mode: if value.fifo_queue {
                jcode_agent_runtime::QueuedMessageMode::Queue
            } else if value.after_yield {
                jcode_agent_runtime::QueuedMessageMode::AfterYield
            } else {
                jcode_agent_runtime::QueuedMessageMode::Steer
            },
            client_id: value.client_id,
            system_reminder: value.system_reminder,
            active_skill: value.active_skill,
            // Editing holds are per-connection; a daemon restart drops them so
            // a crash can never strand a queued prompt.
            editing_by: None,
        }
    }
}

fn dir_path() -> Result<PathBuf> {
    Ok(crate::storage::jcode_dir()?.join("pending-soft-interrupts"))
}

fn path_for_session(session_id: &str) -> Result<PathBuf> {
    Ok(dir_path()?.join(format!("{}.json", session_id)))
}

pub fn load(session_id: &str) -> Result<Vec<SoftInterruptMessage>> {
    let path = path_for_session(session_id)?;
    if !path.exists() {
        return Ok(Vec::new());
    }

    let persisted: Vec<PersistedSoftInterrupt> = crate::storage::read_json(&path)?;
    Ok(persisted
        .into_iter()
        .map(SoftInterruptMessage::from)
        .collect())
}

pub fn take(session_id: &str) -> Result<Vec<SoftInterruptMessage>> {
    let path = path_for_session(session_id)?;
    let loaded = load(session_id)?;
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    Ok(loaded)
}

pub fn overwrite(session_id: &str, interrupts: &[SoftInterruptMessage]) -> Result<()> {
    if interrupts.is_empty() {
        return clear(session_id);
    }

    let path = path_for_session(session_id)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let persisted: Vec<PersistedSoftInterrupt> =
        interrupts.iter().cloned().map(Into::into).collect();
    crate::storage::write_json_fast(&path, &persisted)
}

pub fn append(session_id: &str, interrupt: SoftInterruptMessage) -> Result<()> {
    let mut current = load(session_id)?;
    current.push(interrupt);
    overwrite(session_id, &current)
}

pub fn clear(session_id: &str) -> Result<()> {
    let path = path_for_session(session_id)?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(anyhow::Error::new(error).context(format!(
            "Cannot clear persisted soft interrupts for {session_id}"
        ))),
    }
}

/// Drop persisted interrupts whose caller id is in `client_ids`, returning the
/// ids that were removed.
pub fn remove_by_client_ids(session_id: &str, client_ids: &[String]) -> Result<Vec<String>> {
    let mut current = load(session_id)?;
    let mut removed = Vec::new();
    current.retain(|message| match &message.client_id {
        Some(id) if client_ids.contains(id) => {
            removed.push(id.clone());
            false
        }
        _ => true,
    });
    if !removed.is_empty() {
        overwrite(session_id, &current)?;
    }
    Ok(removed)
}

#[cfg(test)]
#[path = "soft_interrupt_store_tests.rs"]
mod soft_interrupt_store_tests;
