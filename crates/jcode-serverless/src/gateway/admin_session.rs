use super::{LiveTurnProgress, client_view, session_file, session_index, valid_session_id};
use std::path::PathBuf;

/// Resolves `<tenant>/<session>` to a saved gateway session file, rejecting traversal.
pub(super) fn admin_session_path<'a>(
    storage_root: &std::path::Path,
    rest: &'a str,
) -> Option<(&'a str, &'a str, PathBuf)> {
    let (tenant, session) = rest.split_once('/')?;
    if !valid_session_id(tenant) || !valid_session_id(session) {
        return None;
    }
    let file = storage_root
        .join("tenants")
        .join(tenant)
        .join("sessions")
        .join(format!("{session}.json"));
    Some((tenant, session, file))
}

/// Durable queue state, not proof of liveness. A draining generation may own
/// the turn. Unlike crash replay, admission can include worker-bound contexts.
fn admin_awaiting_admission(tenant: &str, session: &str, checkpoint: &serde_json::Value) -> bool {
    use serde::Deserialize;

    // Borrow only queue metadata. A full TurnCheckpoint would copy the entire
    // conversation, including images, on every poll of a waiting session.
    #[derive(Deserialize)]
    struct Admission<'a> {
        tenant_id: &'a str,
        session_id: &'a str,
        provider: &'a str,
        #[serde(alias = "in_flight")]
        unfinished: bool,
        pending_turn_id: Option<&'a str>,
        pending_dispatch: &'a str,
    }

    if !checkpoint["pending_dispatch"].is_string()
        || !checkpoint["prompt"].is_string()
        || !checkpoint["updated_at_unix_s"].is_u64()
        || !(checkpoint["context"].is_null() || checkpoint["context"].is_object())
    {
        return false;
    }
    Admission::deserialize(checkpoint).is_ok_and(|cp| {
        cp.unfinished
            && cp.provider != "worker"
            && crate::isolation::owns_session(tenant, session, cp.tenant_id, cp.session_id)
            && cp.pending_turn_id.is_none_or(valid_session_id)
            && uuid::Uuid::parse_str(cp.pending_dispatch).is_ok()
    })
}

async fn read_optional(path: PathBuf) -> std::io::Result<Option<Vec<u8>>> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub(super) async fn serve(
    stream: &mut super::TcpStream,
    root: PathBuf,
    file: PathBuf,
    tenant: &str,
    session: &str,
    progress: Option<super::LiveTurnProgress>,
) -> anyhow::Result<()> {
    use super::respond;
    let checkpoint = read_optional(file.with_extension("checkpoint.json")).await?;
    let transcript = read_optional(file).await?;
    let scope = (tenant.to_owned(), session.to_owned());
    let view = match tokio::task::spawn_blocking(move || {
        super::client_view::load(&root, &scope.0, &scope.1)
    })
    .await
    {
        Ok(Ok(view)) => view,
        _ => {
            // An unreadable optional display log must never hide a chat.
            super::oplog::log(String::from("gateway client view read failed"));
            None
        }
    };
    match admin_transcript_view((tenant, session), transcript, checkpoint, progress, view) {
        Some(body) => respond(stream, "200 OK", "application/json", &body).await,
        None => {
            respond(
                stream,
                "404 Not Found",
                "text/plain",
                b"no saved transcript",
            )
            .await
        }
    }
}

/// Saved transcripts are only written when a turn completes. Merge the turn
/// checkpoint so sessions whose first (or latest) turn is still running, or
/// died mid-turn, still show their conversation including the pending prompt.
pub(super) fn admin_transcript_view(
    (tenant, session): (&str, &str),
    transcript: Option<Vec<u8>>,
    checkpoint: Option<Vec<u8>>,
    progress: Option<LiveTurnProgress>,
    view: Option<client_view::ClientView>,
) -> Option<Vec<u8>> {
    let checkpoint: Option<serde_json::Value> = checkpoint.and_then(|bytes| {
        let Ok(value) = serde_json::from_slice(&bytes) else {
            return None;
        };
        Some(value)
    });
    let unfinished = checkpoint
        .as_ref()
        .and_then(|c| c.get("unfinished").or_else(|| c.get("in_flight")))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let pending = checkpoint
        .as_ref()
        .filter(|_| unfinished || transcript.is_none());
    let mut saved: serde_json::Value = match &transcript {
        Some(bytes) => {
            let Ok(value) = serde_json::from_slice(bytes) else {
                return None;
            };
            value
        }
        None => serde_json::json!({ "turns": [] }),
    };
    if let Some(obj) = saved.as_object_mut() {
        session_file::remove_receipts(obj);
        // A user-supplied session file cannot stand in for a client report.
        obj.remove("client_view");
        if let Some(view) = &view {
            let Ok(client_view) = serde_json::to_value(view) else {
                return None;
            };
            obj.insert("client_view".into(), client_view);
        }
        let awaiting_admission =
            pending.is_some_and(|cp| admin_awaiting_admission(tenant, session, cp));
        // Saved transcripts can be uploaded by clients. Never trust queue fields there.
        obj.remove("pending_dispatch");
        obj.remove("pending_turn_id");
        obj.insert("awaiting_admission".into(), awaiting_admission.into());
    }
    let encode = |mut view| {
        session_index::redact_replay(&mut view);
        let Ok(bytes) = serde_json::to_vec(&view) else {
            return None;
        };
        Some(bytes)
    };
    let Some(cp) = pending else {
        return (transcript.is_some() || view.is_some())
            .then(|| encode(saved))
            .flatten();
    };
    let prompt = cp["prompt"].as_str().unwrap_or("");
    let mut history = cp["context"]["history"]
        .as_array()
        .or_else(|| {
            saved["context"]["history"]
                .as_array()
                .filter(|h| !h.is_empty())
        })
        .or_else(|| saved["relay_history"].as_array())
        .map_or_else(Vec::new, Clone::clone);
    match &cp["context"]["current_message"] {
        serde_json::Value::Null if !prompt.is_empty() => history.push(serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": prompt}],
        })),
        serde_json::Value::Null => {}
        message => history.push(message.clone()),
    }
    if history.is_empty() {
        return (transcript.is_some() || view.is_some())
            .then(|| encode(saved))
            .flatten();
    }
    if let Some(obj) = saved.as_object_mut() {
        obj.remove("context");
        obj.insert("relay_history".into(), serde_json::Value::Array(history));
        obj.insert("in_flight".into(), unfinished.into());
        // Only this generation's registry can supply live progress.
        obj.insert("live_progress".into(), serde_json::json!(progress));
        obj.insert("turn_started_at".into(), cp["updated_at_unix_s"].clone());
    }
    encode(saved)
}
