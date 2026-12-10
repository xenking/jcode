//! Mode state from the todo list: the active phase, lane or in-progress item
//! named after a declared state wins over anything the judge inferred.

use crate::skill::SkillState;
use jcode_task_types::TodoItem;
use jcode_todo_policy::is_incomplete_todo;
use jcode_todo_policy::stages::{lane_group, stage_layout};

/// The declared state whose id equals `id`, ignoring ASCII case.
pub(super) fn declared<'a>(states: &'a [SkillState], id: &str) -> Option<&'a SkillState> {
    let id = id.trim();
    states
        .iter()
        .find(|state| state.id.eq_ignore_ascii_case(id))
}

fn in_progress(todo: &TodoItem) -> bool {
    todo.status == "in_progress"
}

/// Number of the first staged phase that still has open work.
fn active_phase(todos: &[TodoItem]) -> Option<u32> {
    let refs: Vec<&TodoItem> = todos.iter().collect();
    stage_layout(&refs)
        .into_iter()
        .find(|stage| {
            stage.number.is_some() && stage.item_indices().any(|i| is_incomplete_todo(refs[i]))
        })
        .and_then(|stage| stage.number)
}

/// Names a phase answers to: `N`, `phase N`, `phase-N` and `phaseN`.
fn phase_names(number: u32) -> [String; 4] {
    [
        number.to_string(),
        format!("phase {number}"),
        format!("phase-{number}"),
        format!("phase{number}"),
    ]
}

/// Resolve a state from todos, most specific first: an in-progress item,
/// then the lane of an in-progress item (or of open work in the active
/// phase), then the active phase itself.
pub(super) fn from_todos<'a>(
    states: &'a [SkillState],
    todos: &[TodoItem],
) -> Option<&'a SkillState> {
    if states.is_empty() {
        return None;
    }
    let phase = active_phase(todos);
    let in_phase = |todo: &&TodoItem| phase.is_none() || todo.stage == phase;
    let items = todos
        .iter()
        .filter(|todo| in_progress(todo))
        .find_map(|todo| declared(states, &todo.content));
    let lanes = || {
        let active = todos.iter().filter(|todo| in_progress(todo));
        let open = todos
            .iter()
            .filter(|todo| is_incomplete_todo(todo))
            .filter(in_phase);
        active
            .chain(open)
            .filter_map(lane_group)
            .find_map(|lane| declared(states, &lane))
    };
    let phase_state = || {
        phase_names(phase?)
            .iter()
            .find_map(|name| declared(states, name))
    };
    items.or_else(lanes).or_else(phase_state)
}

/// Plan title plus active phase, so a dismissal is scoped to one task.
pub(super) fn task_key(title: &str, todos: &[TodoItem]) -> String {
    match active_phase(todos) {
        Some(phase) => format!("{title}#{phase}"),
        None => title.to_owned(),
    }
}
