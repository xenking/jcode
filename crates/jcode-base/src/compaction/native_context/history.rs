use std::collections::{HashMap, HashSet};
use std::io::{self, Write};

use sha2::{Digest, Sha256};

use super::{ContentBlock, Session, event_fingerprint};

type Fingerprint = [u8; 32];

pub(super) fn fingerprint(parts: &[&[u8]]) -> Fingerprint {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    hash.finalize().into()
}

pub(super) fn serialized_fingerprint(value: &impl serde::Serialize) -> Option<Fingerprint> {
    struct HashWriter(Sha256);
    impl Write for HashWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut writer = HashWriter(Sha256::new());
    if serde_json::to_writer(&mut writer, value).is_err() {
        return None;
    }
    Some(writer.0.finalize().into())
}

#[derive(Default)]
struct ToolEvents {
    calls: usize,
    results: usize,
}

#[derive(Default)]
pub(super) struct History {
    owner: (String, u64, u64),
    pub(super) events: Vec<Fingerprint>,
    prefixes: Vec<Fingerprint>,
    open: HashSet<String>,
    tool_events: HashMap<String, ToolEvents>,
    group_start: usize,
    group_ordinary: bool,
    closed_groups: [Option<usize>; 2],
    clean_boundaries: Vec<bool>,
    pub(super) considered: bool,
    pub(super) last_dependency: Option<usize>,
    pub(super) last_malformed: Option<usize>,
}

pub(super) fn replay_dependency(block: &ContentBlock) -> bool {
    matches!(
        block,
        ContentBlock::Reasoning { .. }
            | ContentBlock::AnthropicThinking { .. }
            | ContentBlock::OpenAIReasoning { .. }
            | ContentBlock::OpenAICompaction { .. }
            | ContentBlock::ProviderNative { .. }
            | ContentBlock::Unknown
            | ContentBlock::ToolReference { .. }
            | ContentBlock::ToolUse {
                thought_signature: Some(_),
                ..
            }
    )
}

impl History {
    pub(super) fn update(&mut self, session: &Session) {
        if self.owner.0 != session.id()
            || self.owner.1 != session.migration_epoch()
            || self.owner.2 != session.native_context_revision()
            || self.events.len() > session.message_count()
        {
            *self = Self {
                owner: (
                    session.id().to_owned(),
                    session.migration_epoch(),
                    session.native_context_revision(),
                ),
                ..Self::default()
            };
        }
        let start = self.events.len();
        for (offset, row) in session.iter_messages_from(start).enumerate() {
            let index = start + offset;
            let Some(event) = event_fingerprint(session, index) else {
                break;
            };
            let previous = self.prefixes.last().copied().unwrap_or([0; 32]);
            self.prefixes.push(fingerprint(&[&previous, &event]));
            self.events.push(event);
            self.clean_boundaries.push(self.open.is_empty());
            for block in row.content.iter() {
                if replay_dependency(block) {
                    self.last_dependency = Some(index);
                }
                match block {
                    ContentBlock::Text { text, .. } if text == super::STAGE_HINT => {
                        self.considered = true;
                    }
                    ContentBlock::ToolUse {
                        id, name, input, ..
                    } => {
                        self.considered |= super::context_name(name)
                            && matches!(input["action"].as_str(), Some("status" | "fold"));
                        if self.open.is_empty() {
                            self.group_start = index;
                            self.group_ordinary = false;
                        }
                        self.group_ordinary |= !super::context_name(name);
                        let counts = self.tool_events.entry(id.clone()).or_default();
                        counts.calls += 1;
                        if !self.open.insert(id.clone()) || counts.calls > 1 {
                            self.last_malformed = Some(index);
                        }
                    }
                    ContentBlock::ToolResult { tool_use_id, .. } => {
                        let counts = self.tool_events.entry(tool_use_id.clone()).or_default();
                        counts.results += 1;
                        if !self.open.remove(tool_use_id) {
                            self.last_malformed = Some(index);
                        } else if self.open.is_empty() && self.group_ordinary {
                            self.closed_groups = [self.closed_groups[1], Some(self.group_start)];
                        }
                    }
                    _ => {}
                }
            }
        }
        session.mark_native_context_indexed(self.events.len());
    }

    pub(super) fn prefix(&self, end: usize) -> Option<&Fingerprint> {
        self.prefixes.get(end.checked_sub(1)?)
    }

    pub(super) fn boundary(&self, index: usize) -> bool {
        self.clean_boundaries
            .get(index)
            .copied()
            .unwrap_or(index == self.events.len() && self.open.is_empty())
    }

    pub(super) fn unique_pair(&self, id: &str) -> bool {
        self.tool_events
            .get(id)
            .is_some_and(|events| events.calls == 1 && events.results == 1)
    }

    pub(super) fn protected_tail(&self) -> usize {
        self.closed_groups[0].unwrap_or(0)
    }

    pub(super) fn safe_suffix(&self, start: usize) -> bool {
        self.last_dependency.is_none_or(|index| index < start)
            && self.last_malformed.is_none_or(|index| index < start)
    }

    pub(super) fn estimated_suffix(
        &self,
        session: &Session,
        start: usize,
        family: super::TokenFamily,
    ) -> usize {
        session
            .iter_messages_from(start)
            .map(|message| jcode_compaction_core::content_token_estimate(family, &message.content))
            .sum()
    }
}
