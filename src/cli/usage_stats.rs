use anyhow::Result;
use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};

use crate::{
    local_usage::{self, Kind},
    skill::SkillRegistry,
};

pub(super) fn parse_since(input: &str) -> Result<DateTime<Utc>, String> {
    if let Ok(timestamp) = DateTime::parse_from_rfc3339(input) {
        return Ok(timestamp.with_timezone(&Utc));
    }
    NaiveDate::parse_from_str(input, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|date| date.and_utc())
        .ok_or_else(|| "expected YYYY-MM-DD or an RFC 3339 timestamp".into())
}

pub(super) fn run(json: bool, since: Option<DateTime<Utc>>) -> Result<()> {
    let skills = SkillRegistry::load_installed()?;
    let registered = crate::tui::usage_command_names()
        .map(|name| (Kind::SlashCommand, name.trim_start_matches('/').to_owned()))
        .chain(skills.list().into_iter().flat_map(|skill| {
            [Kind::SlashCommand, Kind::SkillLoad, Kind::SkillActivation]
                .map(|kind| (kind, skill.name.clone()))
        }));
    let rows = local_usage::report(registered, since)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    for kind in Kind::ALL {
        let title = match kind {
            Kind::SlashCommand => "Slash commands",
            Kind::SkillLoad => "Skill loads",
            Kind::SkillActivation => "Skill activations",
            Kind::ToolCall => "Tool calls",
        };
        let rows = rows.iter().filter(|row| row.kind == kind);
        let width = rows
            .clone()
            .map(|row| row.name.len())
            .max()
            .unwrap_or(0)
            .max(4);
        println!("{title}");
        println!(
            "  {:<width$} {:>8}  {:<20}  Last used",
            "Name", "Count", "First seen"
        );
        let time = |at: Option<DateTime<Utc>>| {
            at.map_or_else(
                || "-".to_owned(),
                |at| at.to_rfc3339_opts(SecondsFormat::Secs, true),
            )
        };
        for row in rows {
            println!(
                "  {:<width$} {:>8}  {:<20}  {}",
                row.name,
                row.count,
                time(row.first_seen),
                time(row.last_used)
            );
        }
        println!();
    }
    Ok(())
}
