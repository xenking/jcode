//! Catalogs that list one model once per reasoning level.
//!
//! Some providers (Cursor, for one) advertise `deepseek-v4.1-flash-1017-low`,
//! `...-medium` and `...-high` as three catalog ids. They are one model run at
//! three efforts, so a picker should show one row and let the effort control
//! choose the level. This module splits such ids into a *stem* (the id with
//! the level removed) and the level, collapses sibling routes into one route
//! keyed by the stem, and maps a stem plus level back to the concrete id.
//!
//! The stem keeps a trailing `-fast`: speed is a different dimension, and a
//! fast variant stays its own row.

use crate::{ModelRoute, reasoning_effort_rank};

/// The levels a catalog id can carry as its last token, weakest first.
const LEVELS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Split `id` into its stem and effort level.
///
/// `cursor-grok-4.6-high-fast` is `("cursor-grok-4.6-fast", "high")`,
/// `claude-opus-5-thinking-high` is `("claude-opus-5-thinking", "high")`. An id
/// whose last token (ignoring `-fast`) is not a level has no variant split.
pub fn split_effort_variant(id: &str) -> Option<(String, &'static str)> {
    let id = id.trim();
    let (body, fast) = match id.strip_suffix("-fast") {
        Some(body) => (body, true),
        None => (id, false),
    };
    let level = LEVELS.iter().copied().find(|level| {
        body.len() > level.len() + 1
            && body.ends_with(level)
            && body.as_bytes()[body.len() - level.len() - 1] == b'-'
    })?;
    let head = &body[..body.len() - level.len() - 1];
    let stem = if fast {
        format!("{head}-fast")
    } else {
        head.to_string()
    };
    Some((stem, level))
}

/// The effort a stem opens on when none was chosen: `high` (what Cursor labels
/// as the plain model), else `medium`, else the weakest level offered.
pub fn default_variant_effort<'a>(levels: &[&'a str]) -> Option<&'a str> {
    ["high", "medium"]
        .into_iter()
        .find_map(|wanted| levels.iter().copied().find(|level| *level == wanted))
        .or_else(|| levels.first().copied())
}

/// Levels offered for `stem` by the catalog `ids`, weakest first. Empty when
/// fewer than two levels exist (a lone `-high` id is not a choice).
pub fn variant_levels<'a, I>(ids: I, stem: &str) -> Vec<&'static str>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut levels: Vec<&'static str> = ids
        .into_iter()
        .filter_map(split_effort_variant)
        .filter(|(candidate, _)| candidate == stem)
        .map(|(_, level)| level)
        .collect();
    levels.sort_by_key(|level| reasoning_effort_rank(level));
    levels.dedup();
    if levels.len() < 2 {
        levels.clear();
    }
    levels
}

/// The concrete catalog id for `stem` at `level`.
pub fn concrete_variant_id<'a, I>(ids: I, stem: &str, level: &str) -> Option<&'a str>
where
    I: IntoIterator<Item = &'a str>,
{
    ids.into_iter().find(|id| {
        split_effort_variant(id)
            .is_some_and(|(candidate, found)| candidate == stem && found == level)
    })
}

/// Collapse routes that differ only by effort level into one route.
///
/// Routes group by provider, api method, account and stem. A group with two or
/// more levels becomes a single route at the first member's position: its model
/// is the stem and `reasoning_efforts` lists the levels of its available
/// members. Everything else passes through untouched.
pub fn group_effort_variant_routes(routes: Vec<ModelRoute>) -> Vec<ModelRoute> {
    use std::collections::HashMap;

    type Key = (String, String, Option<String>, String);
    let key_of = |route: &ModelRoute| -> Option<Key> {
        let (stem, _) = split_effort_variant(&route.model)?;
        Some((
            route.provider.clone(),
            route.api_method.clone(),
            route.account.clone(),
            stem,
        ))
    };
    let mut levels: HashMap<Key, Vec<&'static str>> = HashMap::new();
    for route in &routes {
        if let (Some(key), Some((_, level))) = (key_of(route), split_effort_variant(&route.model))
        {
            let found = levels.entry(key).or_default();
            if !found.contains(&level) {
                found.push(level);
            }
        }
    }
    let mut grouped: HashMap<Key, ModelRoute> = HashMap::new();
    let mut out = Vec::with_capacity(routes.len());
    let mut order: Vec<Option<Key>> = Vec::with_capacity(routes.len());
    for route in routes {
        let key = key_of(&route).filter(|key| levels.get(key).is_some_and(|l| l.len() >= 2));
        match key {
            None => {
                out.push(route);
                order.push(None);
            }
            Some(key) => {
                let (stem, level) = split_effort_variant(&route.model).expect("keyed by a split");
                match grouped.get_mut(&key) {
                    Some(group) => {
                        group.available |= route.available;
                        if route.available {
                            let efforts = group.reasoning_efforts.get_or_insert_with(Vec::new);
                            if !efforts.iter().any(|known| known == level) {
                                efforts.push(level.to_string());
                            }
                        }
                        if group.usage.is_none() {
                            group.usage = route.usage;
                        }
                    }
                    None => {
                        let mut group = route;
                        group.model = stem;
                        group.reasoning_efforts =
                            Some(if group.available { vec![level.to_string()] } else { vec![] });
                        grouped.insert(key.clone(), group);
                        out.push(ModelRoute {
                            speed_options: Vec::new(),
                            reasoning_efforts: None,
                            model: String::new(),
                            provider: String::new(),
                            api_method: String::new(),
                            available: false,
                            detail: String::new(),
                            cheapness: None,
                            usage: None,
                            account: None,
                            icon: None,
                        });
                        order.push(Some(key));
                    }
                }
            }
        }
    }
    for (slot, key) in out.iter_mut().zip(order) {
        if let Some(key) = key
            && let Some(mut group) = grouped.remove(&key)
        {
            if let Some(efforts) = &mut group.reasoning_efforts {
                efforts.sort_by_key(|level| reasoning_effort_rank(level));
            }
            *slot = group;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(model: &str) -> ModelRoute {
        ModelRoute {
            speed_options: Vec::new(),
            reasoning_efforts: None,
            model: model.into(),
            provider: "Cursor".into(),
            api_method: "cursor".into(),
            available: true,
            detail: String::new(),
            cheapness: None,
            usage: None,
            account: None,
            icon: None,
        }
    }

    #[test]
    fn ids_split_into_a_stem_and_a_level_keeping_the_fast_suffix() {
        assert_eq!(
            split_effort_variant("deepseek-v4.1-flash-1017-high"),
            Some(("deepseek-v4.1-flash-1017".into(), "high"))
        );
        assert_eq!(
            split_effort_variant("cursor-grok-4.6-high-fast"),
            Some(("cursor-grok-4.6-fast".into(), "high"))
        );
        assert_eq!(
            split_effort_variant("claude-opus-5-thinking-xhigh"),
            Some(("claude-opus-5-thinking".into(), "xhigh"))
        );
        assert_eq!(split_effort_variant("composer-2.5"), None);
        assert_eq!(split_effort_variant("composer-2-fast"), None);
        assert_eq!(split_effort_variant("high"), None);
        assert_eq!(split_effort_variant("-high"), None);
    }

    #[test]
    fn sibling_levels_collapse_into_one_route_at_the_first_position() {
        let routes = ["a", "m-none", "m-low", "m-medium", "m-high", "m-max", "z"]
            .map(route)
            .into();
        let grouped = group_effort_variant_routes(routes);
        let ids: Vec<_> = grouped.iter().map(|r| r.model.as_str()).collect();
        assert_eq!(ids, ["a", "m", "z"]);
        assert_eq!(
            grouped[1].reasoning_efforts.as_deref(),
            Some(&["none", "low", "medium", "high", "max"].map(String::from)[..])
        );
    }

    #[test]
    fn a_lone_level_and_unrelated_ids_stay_as_they_are() {
        let grouped = group_effort_variant_routes(vec![route("m-high"), route("n-low"), route("n-fast")]);
        let ids: Vec<_> = grouped.iter().map(|r| r.model.as_str()).collect();
        assert_eq!(ids, ["m-high", "n-low", "n-fast"]);
        assert!(grouped.iter().all(|r| r.reasoning_efforts.is_none()));
    }

    #[test]
    fn fast_siblings_group_apart_from_standard_ones() {
        let grouped = group_effort_variant_routes(
            ["g-low", "g-high", "g-low-fast", "g-high-fast"].map(route).into(),
        );
        let ids: Vec<_> = grouped.iter().map(|r| r.model.as_str()).collect();
        assert_eq!(ids, ["g", "g-fast"]);
    }

    #[test]
    fn different_accounts_never_share_a_row() {
        let mut other = route("m-high");
        other.account = Some("cursor:other".into());
        let grouped = group_effort_variant_routes(vec![route("m-low"), route("m-high"), other]);
        assert_eq!(grouped.len(), 2);
    }

    #[test]
    fn unavailable_levels_are_not_offered() {
        let mut down = route("m-max");
        down.available = false;
        let grouped = group_effort_variant_routes(vec![route("m-low"), down, route("m-high")]);
        assert_eq!(grouped.len(), 1);
        assert_eq!(
            grouped[0].reasoning_efforts.as_deref(),
            Some(&["low", "high"].map(String::from)[..])
        );
    }

    #[test]
    fn a_stem_and_level_map_back_to_the_concrete_id() {
        let ids = ["m-low", "m-high", "m-high-fast", "m-low-fast"];
        assert_eq!(variant_levels(ids, "m"), ["low", "high"]);
        assert_eq!(concrete_variant_id(ids, "m", "high"), Some("m-high"));
        assert_eq!(concrete_variant_id(ids, "m-fast", "low"), Some("m-low-fast"));
        assert_eq!(concrete_variant_id(ids, "m", "max"), None);
        assert!(variant_levels(["m-high"], "m").is_empty());
        assert_eq!(default_variant_effort(&["low", "medium", "max"]), Some("medium"));
        assert_eq!(default_variant_effort(&["low", "max"]), Some("low"));
    }
}
