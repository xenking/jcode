//! The reasoning-level ids behind the grouped rows of the shared route catalog.
//!
//! The catalog folds `m-low`, `m-medium` and `m-high` into one `m` row. No
//! runtime knows `m`, so a selection of that row, and a later effort change,
//! must name a concrete id again. The index of the latest catalog build lives
//! here, process-wide like the route memo it is built with.

use super::ModelRoute;
use jcode_provider_core::effort_variants::{EffortVariantIndex, group_effort_variant_routes};
use std::sync::{LazyLock, RwLock};

static LATEST: LazyLock<RwLock<EffortVariantIndex>> =
    LazyLock::new(|| RwLock::new(EffortVariantIndex::default()));

/// Collapse level-suffixed siblings of any provider into one row and remember
/// the concrete ids behind them. Ids with no level pair pass through.
pub(super) fn group_and_publish(routes: Vec<ModelRoute>) -> Vec<ModelRoute> {
    *LATEST
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) =
        EffortVariantIndex::from_routes(&routes);
    group_effort_variant_routes(routes)
}

fn with_index<T>(read: impl FnOnce(&EffortVariantIndex) -> T) -> T {
    read(
        &LATEST
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    )
}

/// The concrete id to select for a picked row, which may carry a provider
/// prefix (`openai:m`). `current` is the running model, so re-picking a row
/// keeps its level.
pub(super) fn concrete_selection(spec: &str, current: &str) -> Option<String> {
    with_index(|index| {
        if let Some(concrete) = index.select(spec, current) {
            return Some(concrete);
        }
        let (prefix, picked) = spec.split_once(':')?;
        index
            .select(picked, current)
            .map(|concrete| format!("{prefix}:{concrete}"))
    })
}

/// The concrete id of `current`'s row at `level`.
pub(super) fn concrete_at_level(current: &str, level: &str) -> Option<String> {
    with_index(|index| index.at_level(current, level))
}

/// The level `model` runs at and the levels its row offers, when it is a member
/// of a grouped row.
pub(super) fn ladder_of(model: &str) -> Option<(&'static str, Vec<&'static str>)> {
    with_index(|index| Some((index.level_of(model)?, index.levels(model))))
}
