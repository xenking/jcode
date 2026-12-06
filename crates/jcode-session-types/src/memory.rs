//! Client-neutral transcript text for automatic memory injection rows.
//!
//! The daemon writes the same row into session history and sends it to live
//! clients, so a resumed transcript and a streaming one cannot disagree about
//! what was recalled. Both use [`memory_injection_content`]: the label names how
//! many memories were injected, and the detail is the display-only text.

use serde::{Deserialize, Serialize};

/// A memory injection event, stored for replay visualization
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredMemoryInjection {
    /// Human-readable summary (e.g., "🧠 auto-recalled 3 memories")
    pub summary: String,
    /// The recalled memory content that was injected
    pub content: String,
    /// Number of memories recalled
    pub count: u32,
    /// Stable memory IDs included in this injection, used to avoid re-injecting
    /// the same memories after session resume/reload.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub memory_ids: Vec<String>,
    /// Age of memories in milliseconds
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_ms: Option<u64>,
    /// Message index this injection occurred before (for replay timing)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_message: Option<usize>,
    /// The injected entries, in the order `content` lists them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<MemoryDisplayItem>,
    /// Timestamp when injection occurred
    pub timestamp: chrono::DateTime<chrono::Utc>,
}

/// Label for a collapsed memory injection row, e.g. `auto-recalled 3 memories`.
pub fn memory_injection_label(count: usize) -> String {
    if count == 1 {
        "auto-recalled 1 memory".to_string()
    } else {
        format!("auto-recalled {count} memories")
    }
}

/// Row body for a memory injection: `label`, blank line, display text.
pub fn memory_injection_content(count: usize, display_prompt: &str) -> String {
    let label = memory_injection_label(count);
    let display = display_prompt.trim();
    if display.is_empty() {
        label
    } else {
        format!("{label}\n\n{display}")
    }
}

/// Display-only view of what one memory operation read or wrote. Clients
/// draw entries from `items`, never by parsing the model-visible text, whose
/// numbered lists cannot be told apart from the numbered entries around them.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MemoryDisplay {
    pub action: MemoryDisplayAction,
    /// The search or recall query, when the operation had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// Entries in the order the model-visible text lists them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<MemoryDisplayItem>,
}

impl MemoryDisplay {
    /// The display of an automatic injection, absent when its entries were not
    /// recorded (older sessions): clients then show the stored text whole.
    pub fn auto_recalled(items: &[MemoryDisplayItem]) -> Option<Box<Self>> {
        (!items.is_empty()).then(|| {
            Box::new(Self {
                action: MemoryDisplayAction::AutoRecalled,
                query: None,
                items: items.to_vec(),
            })
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryDisplayAction {
    /// Injected into the prompt by the memory pipeline.
    AutoRecalled,
    Recalled,
    Searched,
    Listed,
    Related,
    Saved,
    Tagged,
    Linked,
    Forgot,
    /// An action this client does not know yet.
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MemoryDisplayItem {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// `fact`, `preference`, `correction`, `entity` or a custom name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    /// The memory text as stored. It is Markdown.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
    /// `project` or `global`, when the operation knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Relevance score of a recall, 0 to 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relevance: Option<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_numbered_list_inside_one_memory_stays_one_item_on_the_wire() {
        let display = MemoryDisplay {
            action: MemoryDisplayAction::Recalled,
            query: None,
            items: vec![MemoryDisplayItem {
                id: "mem_1".into(),
                category: "fact".into(),
                content: "Deploy order:\n1. build\n2. test\n3. ship".into(),
                tags: vec![],
                updated_at: None,
                scope: None,
                relevance: None,
            }],
        };
        let wire = serde_json::to_value(&display).unwrap();
        assert_eq!(wire["action"], "recalled");
        let back: MemoryDisplay = serde_json::from_value(wire).unwrap();
        assert_eq!(back.items.len(), 1);
        assert_eq!(back, display);
        let future: MemoryDisplay =
            serde_json::from_value(serde_json::json!({"action": "consolidated"})).unwrap();
        assert_eq!(future.action, MemoryDisplayAction::Other);
    }

    #[test]
    fn the_label_counts_memories_and_stays_singular_for_one() {
        assert_eq!(memory_injection_label(1), "auto-recalled 1 memory");
        assert_eq!(memory_injection_label(3), "auto-recalled 3 memories");
        assert_eq!(memory_injection_label(0), "auto-recalled 0 memories");
    }

    #[test]
    fn the_row_body_is_a_collapsible_label_and_detail() {
        let body = memory_injection_content(2, "- [fact] the build uses mold\n");
        assert_eq!(
            body.split_once("\n\n").unwrap().0,
            "auto-recalled 2 memories"
        );
        assert_eq!(
            body.split_once("\n\n").unwrap().1,
            "- [fact] the build uses mold"
        );
        assert_eq!(memory_injection_content(1, "   "), "auto-recalled 1 memory");
    }
}
