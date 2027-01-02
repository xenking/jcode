use super::tool_result_dir;
use jcode_session_types::AskRecord;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

type Records = HashMap<String, Box<AskRecord>>;

fn read(path: &Path) -> anyhow::Result<Records> {
    if !path.try_exists()? {
        return Ok(Records::new());
    }
    crate::storage::read_json_sidecar(path)
}

pub(super) fn load(session_id: &str) -> anyhow::Result<Records> {
    read(&tool_result_dir(session_id)?.join("open-asks.json"))
}

impl super::Session {
    pub fn settled_open_ask(&self, call_id: &str) -> anyhow::Result<Option<Box<AskRecord>>> {
        Ok(load(self.id())?.remove(call_id))
    }
}

// Ask answers are accepted without the agent lock. Keep the display record
// separate from the immutable tool result the provider has already seen.
pub fn store_open_ask(session_id: &str, call_id: &str, record: &AskRecord) -> anyhow::Result<()> {
    static WRITE: Mutex<()> = Mutex::new(());
    let _write = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let path = tool_result_dir(session_id)?.join("open-asks.json");
    let mut records = read(&path)?;
    records.insert(call_id.to_owned(), Box::new(record.clone()));
    crate::storage::write_json_secret_sidecar(&path, &records)
}
