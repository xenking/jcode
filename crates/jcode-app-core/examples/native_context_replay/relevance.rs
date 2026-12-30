//! Optional protocol 9. Intent comes from the prefix before the saved tool call.
//! Future references and outcomes are derived by a separate process.
use super::{Session, arm::CallIntent};
use jcode_message_types::{ContentBlock, Role};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

#[derive(Default, Serialize)]
pub(super) struct Selection {
    pub intent_seen: usize,
    pub intent_unavailable: usize,
    pub rank_eligible: usize,
    pub rank_applied: usize,
    pub rank_fallback: usize,
    pub rank_lexical: usize,
    pub rank_neural: usize,
    pub rank_hybrid: usize,
    pub semantic_calls: usize,
    pub cold_calls: usize,
    pub queue_ns: u128,
    pub scoring_ns: u128,
    pub read_excluded: usize,
    pub rank_items: usize,
    #[serde(skip)]
    pub records: Vec<Value>,
    #[serde(skip)]
    intents: HashMap<String, CallIntent>,
    #[serde(skip)]
    hash: Sha256,
}

impl Selection {
    pub(super) fn capture(&mut self, prefix: &Session, row: &super::StoredMessage) {
        if !matches!(row.role, Role::Assistant) {
            return;
        }
        let messages = prefix.iter_messages();
        let history = messages.as_slice();
        for block in &row.content {
            let ContentBlock::ToolUse {
                id, name, input, ..
            } = block
            else {
                continue;
            };
            let latest = jcode_base::session::last_user_prompt(history);
            let task = if prefix.is_swarm_worker() {
                history
                    .iter()
                    .find_map(|m| jcode_base::session::last_user_prompt(std::slice::from_ref(m)))
            } else {
                None
            };
            let intent = CallIntent::capture(name, input, latest, task);
            for text in [&row.id[..], id, name, intent.text()] {
                self.hash.update((text.len() as u64).to_le_bytes());
                self.hash.update(text.as_bytes());
            }
            if intent.text().is_empty() {
                self.intent_unavailable += 1;
            } else {
                self.intent_seen += 1;
            }
            self.intents.insert(id.clone(), intent);
        }
    }

    pub(super) fn take(&mut self, key: &str) -> Option<CallIntent> {
        self.intents.remove(key)
    }

    pub(super) fn fingerprint(&self) -> String {
        format!("{:x}", self.hash.clone().finalize())
    }

    pub(super) fn result(
        &mut self,
        id: &str,
        kind: &str,
        raw_bytes: usize,
        digest: &str,
        shown: &str,
        decision: Option<Value>,
    ) {
        // Store no user strings. Only output-line fingerprints can be joined to the
        // private exact original. Duplicated lines remain ambiguous in stock views.
        let receipt = shown.starts_with(&format!(
            "Context digest ({raw_bytes} bytes): result:{digest}. Use read_result."
        ));
        if raw_bytes < 1024 && decision.is_none() {
            return;
        }
        self.read_excluded += usize::from(kind == "read");
        let lines: Vec<_> = if receipt {
            shown
                .lines()
                .skip(1)
                .take(2048)
                .map(|line| format!("{:x}", Sha256::digest(line)))
                .collect()
        } else {
            Vec::new()
        };
        self.records.push(json!({
            "call_sha256":format!("{:x}",Sha256::digest(id)), "tool":kind,
            "original_sha256":digest,"original_bytes":raw_bytes,
            "shown_sha256":format!("{:x}",Sha256::digest(shown)),"shown_bytes":shown.len(),
            "digest":receipt, "line_hashes":lines, "measurement":decision
        }));
    }
}
