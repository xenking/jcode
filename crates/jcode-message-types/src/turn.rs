use super::{ContentBlock, Message, Role};
use chrono::{DateTime, Utc};
use std::sync::Arc;

pub fn ends_with_fresh_user_turn(messages: &[Message]) -> bool {
    for msg in messages.iter().rev() {
        if msg.role != Role::User {
            return false;
        }

        if msg
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
        {
            return false;
        }

        if msg.content.is_empty() {
            return false;
        }

        let mut saw_user_text = false;
        for block in &msg.content {
            match block {
                ContentBlock::Text { text, .. } => {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() && !trimmed.starts_with("<system-reminder>") {
                        saw_user_text = true;
                    }
                }
                _ => return false,
            }
        }

        if saw_user_text {
            return true;
        }

        if msg.is_internal_system_reminder() {
            continue;
        }

        return false;
    }

    false
}

/// The effective reasoning mode of a turn that requested Persistent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum PersistentTurnState {
    Persistent {
        started_at: DateTime<Utc>,
        deadline: DateTime<Utc>,
    },
    FellBackToMax,
}

/// ChatGPT client budgets, effective after the last message seen at each
/// change. Replayed prompts must retain their original deadline and WS prefix.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PersistentBudgets(Arc<Vec<BudgetChange>>);

type BudgetChange = (Option<DateTime<Utc>>, u16);

impl PersistentBudgets {
    pub const DEFAULT_MINUTES: u16 = 24 * 60;
    pub const MIN_MINUTES: u16 = 1;
    pub const MAX_MINUTES: u16 = Self::DEFAULT_MINUTES;

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn current(&self) -> u16 {
        Self::minutes(self.0.last())
    }

    pub fn at(&self, start: DateTime<Utc>) -> u16 {
        let end = self.0.partition_point(|(after, _)| *after < Some(start));
        Self::minutes(self.0[..end].last())
    }

    fn minutes(entry: Option<&BudgetChange>) -> u16 {
        entry
            .map(|(_, m)| *m)
            .filter(|m| (Self::MIN_MINUTES..=Self::MAX_MINUTES).contains(m))
            .unwrap_or(Self::DEFAULT_MINUTES)
    }

    pub fn changed_after(&self, after: Option<DateTime<Utc>>, minutes: u16) -> Option<Self> {
        if !(Self::MIN_MINUTES..=Self::MAX_MINUTES).contains(&minutes) {
            return None;
        }
        let end = self.0.partition_point(|(when, _)| *when < after);
        let mut entries = self.0[..end].to_vec();
        if Self::minutes(entries.last()) != minutes {
            entries.push((after, minutes));
        }
        Some(Self(Arc::new(entries)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistent_budget_changes_only_future_prompts_and_coalesces_idle_edits() {
        let start = DateTime::<Utc>::UNIX_EPOCH;
        let future = start + chrono::Duration::minutes(5);
        let defaults = PersistentBudgets::default();
        assert!(defaults.changed_after(None, 0).is_none());
        assert!(defaults.changed_after(None, 1441).is_none());
        let first = defaults.changed_after(None, 90).unwrap();
        let edited = first
            .changed_after(Some(start), 60)
            .unwrap()
            .changed_after(Some(start), 1)
            .unwrap();
        assert_eq!(edited.0.len(), 2);
        assert_eq!(edited.at(start), 90);
        assert_eq!(edited.at(future), 1);
        let reset = edited.changed_after(Some(future), 1440).unwrap();
        assert_eq!(reset.current(), 1440);
        assert_eq!(reset.at(future), 1);
        assert_eq!(first.current(), 90);
        assert_eq!(defaults.at(start), 1440);
    }
}
