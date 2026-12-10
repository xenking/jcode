//! Client-facing skill advice: the pending skill suggestion and the state of
//! each pinned mode. Display-only: none of it is ever part of model input.

use serde::{Deserialize, Serialize};

/// Everything a client shows for skill advice in one session. Sent whole on
/// every change, so a client replaces its copy instead of merging.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillAdvice {
    /// The skill the judge proposes, or `None` when there is nothing to offer.
    #[serde(default)]
    pub suggestion: Option<SkillSuggestion>,
    /// One entry per pinned mode that declares `states` and has a current one.
    #[serde(default)]
    pub mode_states: Vec<ModeState>,
    /// The user muted suggestions for this session.
    #[serde(default)]
    pub muted: bool,
}

/// One proposed skill. Accept by invoking the skill exactly like a typed
/// `/<skill>`; dismiss with the `skill_suggestion` runtime command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSuggestion {
    /// Opaque id, unique per suggestion. Dismissals name it.
    pub id: String,
    /// Skill name, as typed after `/`.
    pub skill: String,
    /// One short sentence from the judge on why the skill fits now.
    pub reason: String,
    /// Whether the skill is a session mode.
    pub is_mode: bool,
}

/// Where a mode's current state came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModeStateSource {
    /// An active todo phase, lane or in-progress item is named after the state.
    Todo,
    /// The suggestion judge inferred it from the recent turns.
    Judge,
}

/// The current state of one pinned mode, as declared in its `states`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeState {
    /// Pinned mode (skill) name.
    pub mode: String,
    /// Declared state id.
    pub state: String,
    /// Declared label, or the id when the mode declares none.
    pub label: String,
    /// Declared icon, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub source: ModeStateSource,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advice_wire_shape_is_stable() {
        let advice = SkillAdvice {
            suggestion: Some(SkillSuggestion {
                id: "sug-1".into(),
                skill: "review-mode".into(),
                reason: "The change is ready for review.".into(),
                is_mode: true,
            }),
            mode_states: vec![ModeState {
                mode: "review-mode".into(),
                state: "plan".into(),
                label: "Planning".into(),
                icon: None,
                source: ModeStateSource::Todo,
            }],
            muted: false,
        };
        assert_eq!(
            serde_json::to_value(&advice).unwrap(),
            serde_json::json!({
                "suggestion": {"id": "sug-1", "skill": "review-mode",
                    "reason": "The change is ready for review.", "is_mode": true},
                "mode_states": [{"mode": "review-mode", "state": "plan", "label": "Planning",
                    "source": "todo"}],
                "muted": false,
            })
        );
        let empty: SkillAdvice = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, SkillAdvice::default());
    }
}
