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
/// whose last token (ignoring `-fast` and `-thinking`) is not a level has no
/// variant split.
pub fn split_effort_variant(id: &str) -> Option<(String, &'static str)> {
    let id = id.trim();
    let (body, fast) = match id.strip_suffix("-fast") {
        Some(body) => (body, true),
        None => (id, false),
    };
    // Older Cursor ids put the level before `-thinking`
    // (`claude-4.6-opus-high-thinking`), newer ones after it.
    let (body, thinking) = match body.strip_suffix("-thinking") {
        Some(body) => (body, true),
        None => (body, false),
    };
    let level = LEVELS.iter().copied().find(|level| {
        body.len() > level.len() + 1
            && body.ends_with(level)
            && body.as_bytes()[body.len() - level.len() - 1] == b'-'
    })?;
    let mut stem = body[..body.len() - level.len() - 1].to_string();
    if thinking {
        stem.push_str("-thinking");
    }
    if fast {
        stem.push_str("-fast");
    }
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
    // A route's group and its own level. An id with no level is the stem
    // itself, so a bare `grok-4.7` beside `grok-4.7-low` is one model.
    let member_of = |route: &ModelRoute| -> (Key, Option<&'static str>) {
        let (stem, level) = match split_effort_variant(&route.model) {
            Some((stem, level)) => (stem, Some(level)),
            None => (route.model.trim().to_string(), None),
        };
        (
            (
                route.provider.clone(),
                route.api_method.clone(),
                route.account.clone(),
                stem,
            ),
            level,
        )
    };
    let mut levels: HashMap<Key, Vec<&'static str>> = HashMap::new();
    for route in &routes {
        if let (key, Some(level)) = member_of(route) {
            let found = levels.entry(key).or_default();
            if !found.contains(&level) {
                found.push(level);
            }
        }
    }
    levels.retain(|_, found| found.len() >= 2);

    // Slot index per group, so the row keeps the position of its first member.
    let mut slots: HashMap<Key, usize> = HashMap::new();
    let mut out: Vec<ModelRoute> = Vec::with_capacity(routes.len());
    for route in routes {
        let (key, level) = member_of(&route);
        if !levels.contains_key(&key) {
            out.push(route);
            continue;
        }
        match slots.get(&key) {
            Some(&slot) => {
                let group = &mut out[slot];
                group.available |= route.available;
                if let (Some(level), true) = (level, route.available) {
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
                group.model = key.3.clone();
                group.reasoning_efforts = Some(match level {
                    Some(level) if group.available => vec![level.to_string()],
                    _ => Vec::new(),
                });
                slots.insert(key, out.len());
                out.push(group);
            }
        }
    }
    for group in out.iter_mut() {
        if let Some(efforts) = &mut group.reasoning_efforts {
            efforts.sort_by_key(|level| reasoning_effort_rank(level));
        }
    }
    out
}

/// The ids behind a grouped catalog, kept so a picked row maps back to the
/// concrete id a provider knows.
///
/// A grouped row is named by its stem (`acme-think`), which no runtime
/// recognises. The index holds every offered id of a stem that has two or more
/// levels, so a selection or an effort change can name the real id again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffortVariantIndex {
    ids: Vec<String>,
}

impl EffortVariantIndex {
    /// Index the offered routes of a catalog. Only stems with two or more
    /// levels are kept, with their members and their bare id when listed.
    pub fn from_routes(routes: &[ModelRoute]) -> Self {
        use std::collections::{HashMap, HashSet};
        let offered: Vec<&str> = routes
            .iter()
            .filter(|route| route.available)
            .map(|route| route.model.trim())
            .collect();
        let mut levels: HashMap<String, HashSet<&'static str>> = HashMap::new();
        for id in &offered {
            if let Some((stem, level)) = split_effort_variant(id) {
                levels.entry(stem).or_default().insert(level);
            }
        }
        levels.retain(|_, found| found.len() >= 2);
        let mut ids: Vec<String> = offered
            .into_iter()
            .filter(|id| match split_effort_variant(id) {
                Some((stem, _)) => levels.contains_key(&stem),
                None => levels.contains_key(*id),
            })
            .map(str::to_string)
            .collect();
        ids.sort();
        ids.dedup();
        Self { ids }
    }

    fn stem_of(model: &str) -> String {
        split_effort_variant(model).map_or_else(|| model.trim().to_string(), |(stem, _)| stem)
    }

    fn ids(&self) -> impl Iterator<Item = &str> {
        self.ids.iter().map(String::as_str)
    }

    /// Levels the catalog offers for the model's stem, weakest first. Empty
    /// when the model is not part of a grouped row.
    pub fn levels(&self, model: &str) -> Vec<&'static str> {
        variant_levels(self.ids(), &Self::stem_of(model))
    }

    /// The level a concrete id carries, when it belongs to a grouped row.
    pub fn level_of(&self, model: &str) -> Option<&'static str> {
        let (_, level) = split_effort_variant(model)?;
        (!self.levels(model).is_empty()).then_some(level)
    }

    /// The concrete id to run when a grouped row (`picked`) is chosen. A model
    /// already running at some level of the same row keeps that level.
    /// `None` when `picked` is not a grouped stem, or is itself a listed id.
    pub fn select(&self, picked: &str, current: &str) -> Option<String> {
        let picked = picked.trim();
        if split_effort_variant(picked).is_some() || self.ids().any(|id| id == picked) {
            return None;
        }
        let levels = self.levels(picked);
        if levels.is_empty() {
            return None;
        }
        let kept = self
            .level_of(current)
            .filter(|_| Self::stem_of(current) == picked);
        let level = kept.or_else(|| default_variant_effort(&levels))?;
        concrete_variant_id(self.ids(), picked, level).map(str::to_string)
    }

    /// The concrete id for the row `current` belongs to, at `level`.
    pub fn at_level(&self, current: &str, level: &str) -> Option<String> {
        let level = level.trim().to_ascii_lowercase();
        concrete_variant_id(self.ids(), &Self::stem_of(current), &level).map(str::to_string)
    }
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
        // Cursor's older ids put the level before `-thinking`.
        assert_eq!(
            split_effort_variant("claude-4.6-opus-high-thinking"),
            Some(("claude-4.6-opus-thinking".into(), "high"))
        );
        assert_eq!(
            split_effort_variant("claude-4.6-opus-max-thinking-fast"),
            Some(("claude-4.6-opus-thinking-fast".into(), "max"))
        );
        assert_eq!(split_effort_variant("claude-4.5-sonnet-thinking"), None);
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
        let grouped =
            group_effort_variant_routes(vec![route("m-high"), route("n-low"), route("n-fast")]);
        let ids: Vec<_> = grouped.iter().map(|r| r.model.as_str()).collect();
        assert_eq!(ids, ["m-high", "n-low", "n-fast"]);
        assert!(grouped.iter().all(|r| r.reasoning_efforts.is_none()));
    }

    #[test]
    fn fast_siblings_group_apart_from_standard_ones() {
        let grouped = group_effort_variant_routes(
            ["g-low", "g-high", "g-low-fast", "g-high-fast"]
                .map(route)
                .into(),
        );
        let ids: Vec<_> = grouped.iter().map(|r| r.model.as_str()).collect();
        assert_eq!(ids, ["g", "g-fast"]);
    }

    /// A catalog that lists the bare id beside its levelled siblings (`grok-4.7`
    /// with `grok-4.7-low`/`-high`) names one model: the bare id is the row.
    #[test]
    fn a_bare_id_beside_its_levels_is_absorbed_into_the_row() {
        let grouped = group_effort_variant_routes(
            ["grok-4.7", "grok-4.7-low", "other", "grok-4.7-high"]
                .map(route)
                .into(),
        );
        let ids: Vec<_> = grouped.iter().map(|r| r.model.as_str()).collect();
        assert_eq!(ids, ["grok-4.7", "other"]);
        assert_eq!(
            grouped[0].reasoning_efforts.as_deref(),
            Some(&["low", "high"].map(String::from)[..])
        );
        // A lone level beside its bare id is no choice: both stay.
        let lone = group_effort_variant_routes(["grok-4.7", "grok-4.7-low"].map(route).into());
        assert_eq!(lone.len(), 2);
    }

    /// Ids taken from a real Cursor catalog: bare ids beside levelled ones, and
    /// the older `<level>-thinking` order.
    #[test]
    fn a_real_cursor_catalog_slice_collapses_to_one_row_per_model() {
        let grouped = group_effort_variant_routes(
            [
                "default",
                "gpt-5.3-codex",
                "gpt-5.3-codex-low",
                "gpt-5.3-codex-high",
                "gpt-5.3-codex-xhigh",
                "composer-2.5",
                "composer-2.5-fast",
                "claude-4.6-opus-high",
                "claude-4.6-opus-max",
                "claude-4.6-opus-high-thinking",
                "claude-4.6-opus-max-thinking",
                "claude-4.5-sonnet",
                "claude-4.5-sonnet-thinking",
                "deepseek-v41-flash-1017-none",
                "deepseek-v41-flash-1017-max",
            ]
            .map(route)
            .into(),
        );
        let ids: Vec<_> = grouped.iter().map(|r| r.model.as_str()).collect();
        assert_eq!(
            ids,
            [
                "default",
                "gpt-5.3-codex",
                "composer-2.5",
                "composer-2.5-fast",
                "claude-4.6-opus",
                "claude-4.6-opus-thinking",
                "claude-4.5-sonnet",
                "claude-4.5-sonnet-thinking",
                "deepseek-v41-flash-1017",
            ]
        );
        assert_eq!(
            grouped[1].reasoning_efforts.as_deref(),
            Some(&["low", "high", "xhigh"].map(String::from)[..])
        );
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
        assert_eq!(
            concrete_variant_id(ids, "m-fast", "low"),
            Some("m-low-fast")
        );
        assert_eq!(concrete_variant_id(ids, "m", "max"), None);
        assert!(variant_levels(["m-high"], "m").is_empty());
        assert_eq!(
            default_variant_effort(&["low", "medium", "max"]),
            Some("medium")
        );
        assert_eq!(default_variant_effort(&["low", "max"]), Some("low"));
    }

    #[test]
    fn the_index_maps_a_grouped_row_back_to_concrete_ids() {
        let index = EffortVariantIndex::from_routes(
            &[
                "m-low",
                "m-high",
                "m-medium",
                "plain",
                "lone-high",
                "g",
                "g-low",
                "g-high",
            ]
            .map(route),
        );
        assert_eq!(index.levels("m-low"), ["low", "medium", "high"]);
        assert_eq!(index.levels("plain"), Vec::<&str>::new());
        assert_eq!(index.levels("lone-high"), Vec::<&str>::new());
        assert_eq!(index.level_of("m-medium"), Some("medium"));
        assert_eq!(index.level_of("plain"), None);
        // The row opens on the default level, then keeps the one running.
        assert_eq!(index.select("m", "plain").as_deref(), Some("m-high"));
        assert_eq!(index.select("m", "m-low").as_deref(), Some("m-low"));
        assert_eq!(index.select("m", "other-low").as_deref(), Some("m-high"));
        // A concrete id, a lone level, an unknown id and a listed bare id pass through.
        assert_eq!(index.select("m-low", "plain"), None);
        assert_eq!(index.select("lone-high", "plain"), None);
        assert_eq!(index.select("nope", "plain"), None);
        assert_eq!(index.select("g", "plain"), None);
        assert_eq!(index.at_level("m-high", " LOW ").as_deref(), Some("m-low"));
        assert_eq!(index.at_level("g", "high").as_deref(), Some("g-high"));
        assert_eq!(index.at_level("m-high", "max"), None);
        assert_eq!(index.at_level("plain", "low"), None);
    }

    #[test]
    fn the_index_leaves_out_unavailable_levels() {
        let mut down = route("m-max");
        down.available = false;
        let index = EffortVariantIndex::from_routes(&[route("m-low"), down, route("m-high")]);
        assert_eq!(index.levels("m"), ["low", "high"]);
        assert_eq!(index.at_level("m-low", "max"), None);
    }
}
