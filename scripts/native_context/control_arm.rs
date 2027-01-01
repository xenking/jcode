//! The only replacement in the control checkout. It has no product changes.
use super::{CompactionManager, CompactionReplayFormat, Metrics, Session};
use jcode_app_core::tool::Registry;
use std::io;

pub(super) async fn setup(
    _: &mut Registry,
    _: &CompactionManager,
    _: &Session,
    _: CompactionReplayFormat,
    metrics: &mut Metrics,
) {
    metrics.mode = "off";
    metrics.fold_gate = "off";
}

pub(super) fn boundary(
    _: &mut Session,
    _: &mut CompactionManager,
    _: CompactionReplayFormat,
    _: &mut Metrics,
) -> io::Result<bool> {
    Ok(false)
}

#[path = "../../crates/jcode-app-core/src/context_selection/intent.rs"]
mod intent;
pub(super) use intent::CallIntent;
pub(super) async fn bind_selection(
    _: &mut Registry,
    _: &jcode_app_core::tool::ToolContext,
    _: CallIntent,
) {
}
pub(super) fn measurement(
    _: &Registry,
    _: &mut super::relevance::Selection,
) -> Option<serde_json::Value> {
    None
}
