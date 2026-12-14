//! Name-only usage statistics. Callers must pass names from their registries, never raw input.

mod journal;
#[cfg(test)]
mod tests;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io, path::PathBuf};

pub const UNKNOWN_COMMAND: &str = "<unknown>";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    SlashCommand,
    SkillLoad,
    SkillActivation,
    ToolCall,
}

impl Kind {
    pub const ALL: [Self; 4] = [
        Self::SlashCommand,
        Self::SkillLoad,
        Self::SkillActivation,
        Self::ToolCall,
    ];
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
    Tui,
    DesktopBridge,
    #[default]
    Headless,
}

tokio::task_local! {
    static REQUEST_SURFACE: Surface;
}

impl Surface {
    pub fn from_client_name(name: Option<&str>) -> Self {
        match name.and_then(|name| name.split('/').next()) {
            Some("jcode-tui") => Self::Tui,
            Some(name) if name == "jcode-desktop" || name.starts_with("jcode-desktop-") => {
                Self::DesktopBridge
            }
            _ => Self::Headless,
        }
    }

    pub fn current() -> Self {
        REQUEST_SURFACE
            .try_with(|surface| *surface)
            .unwrap_or_default()
    }

    pub fn scope<F: std::future::Future>(
        self,
        future: F,
    ) -> impl std::future::Future<Output = F::Output> {
        REQUEST_SURFACE.scope(self, future)
    }
}

#[derive(Serialize, Deserialize)]
struct Event<'a> {
    kind: Kind,
    name: std::borrow::Cow<'a, str>,
    timestamp: DateTime<Utc>,
    surface: Surface,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Row {
    pub kind: Kind,
    pub name: String,
    pub count: u64,
    pub first_seen: Option<DateTime<Utc>>,
    pub last_used: Option<DateTime<Utc>>,
}

impl Row {
    fn new(kind: Kind, name: String) -> Self {
        Self {
            kind,
            name,
            count: 0,
            first_seen: None,
            last_used: None,
        }
    }

    fn count(&mut self, timestamp: DateTime<Utc>) {
        self.count += 1;
        self.first_seen = Some(
            self.first_seen
                .map_or(timestamp, |first| first.min(timestamp)),
        );
        self.last_used = Some(self.last_used.map_or(timestamp, |last| last.max(timestamp)));
    }
}

pub fn record(kind: Kind, name: &str, surface: Surface) {
    if crate::session::default_is_test_session() || !crate::config::config().usage_stats.enabled {
        return;
    }
    // Reject path separators, controls and anything outside the identifier alphabet.
    if !(matches!((kind, name), (Kind::SlashCommand, UNKNOWN_COMMAND | "?"))
        || (!name.is_empty()
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.' | '+'))))
    {
        return;
    }
    if let Err(error) = journal_path().and_then(|path| {
        journal::append(
            &path,
            &Event {
                kind,
                name: name.into(),
                timestamp: Utc::now(),
                surface,
            },
        )
    }) {
        crate::logging::debug(&format!("Local usage journal write failed: {error}"));
    }
}

pub fn report(
    registered: impl IntoIterator<Item = (Kind, String)>,
    since: Option<DateTime<Utc>>,
) -> io::Result<Vec<Row>> {
    let mut rows = BTreeMap::new();
    for (kind, name) in registered {
        rows.insert((kind, name.clone()), Row::new(kind, name));
    }
    journal::visit(&journal_path()?, |event| {
        if since.is_none_or(|since| event.timestamp >= since) {
            let name = event.name.into_owned();
            rows.entry((event.kind, name.clone()))
                .or_insert_with(|| Row::new(event.kind, name))
                .count(event.timestamp);
        }
    })?;
    Ok(rows.into_values().collect())
}

fn journal_path() -> io::Result<PathBuf> {
    Ok(crate::storage::jcode_dir()
        .map_err(io::Error::other)?
        .join("usage/events.jsonl"))
}
