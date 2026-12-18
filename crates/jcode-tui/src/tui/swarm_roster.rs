use ratatui::text::Line;

use crate::protocol::swarm_roster::{
    RosterLifecycle, RosterLink, RosterPath, RosterRow, RosterStop,
};

pub(super) fn lines(rows: &[RosterRow], width: u16, height: u16) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    rows.iter()
        .take(usize::from(height))
        .map(|row| {
            let lifecycle = match row.execution.as_ref().map(|execution| &execution.lifecycle) {
                None => "No status yet",
                Some(RosterLifecycle::Idle) => "Idle",
                Some(RosterLifecycle::Running) => "Running",
                Some(RosterLifecycle::Waiting) => "Waiting",
                Some(RosterLifecycle::Blocked) => "Blocked",
                Some(RosterLifecycle::Completed) => "Completed",
                Some(RosterLifecycle::Failed) => "Failed",
                Some(RosterLifecycle::Stopped { .. }) => {
                    if row.best_effort_stop {
                        "Stopped (best effort)"
                    } else {
                        "Stopped"
                    }
                }
            };
            let mut text = format!("{}  {lifecycle}", row.address);
            if let Some(stop) = &row.stop {
                match stop {
                    RosterStop::Pending => {
                        text.push_str(&format!("  Stop pending on {}", row.host))
                    }
                    RosterStop::Refused { detail } => {
                        text.push_str(&format!("  Stop refused: {detail}"))
                    }
                    RosterStop::Unconfirmed { detail } => text.push_str(&format!("  {detail}")),
                }
            }
            match row.link {
                RosterLink::Local | RosterLink::Connected => {}
                RosterLink::Connecting => text.push_str("  Connecting"),
                RosterLink::Unreachable => {
                    let seen = row
                        .last_seen_unix_ms
                        .and_then(|ms| match i64::try_from(ms) {
                            Ok(ms) => chrono::DateTime::from_timestamp_millis(ms),
                            Err(_) => None,
                        });
                    if let Some(seen) = seen {
                        text.push_str(&format!(
                            "  Unreachable (last seen {})",
                            seen.format("%H:%M:%S UTC")
                        ));
                    } else {
                        text.push_str("  Unreachable (never seen)");
                    }
                }
            }
            match row.path {
                Some(RosterPath::Direct) => text.push_str("  Direct"),
                Some(RosterPath::Relayed) => text.push_str("  Relayed"),
                None => {}
            }
            if let Some(gap) = row.gap {
                text.push_str(&format!("  Gap {}–{}", gap.first, gap.last));
            } else if let Some(hole) = row.history_hole {
                text.push_str(&format!("  History gap {}–{}", hole.first, hole.last));
            }
            if let Some(coordinator) = &row.coordinator {
                text.push_str(&format!("  Coordinator {coordinator}"));
            }
            let clean: String = text
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect();
            jcode_tui_render::truncate_line_with_ellipsis_to_width(
                &Line::from(clean),
                usize::from(width),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::swarm_roster::Execution;

    #[test]
    fn narrow_roster_keeps_one_terminal_row_and_wide_roster_shows_independent_states() {
        let row = RosterRow {
            seat_id: "s".into(),
            address: "fox@worker".into(),
            host: "worker".into(),
            execution: Some(Execution {
                lifecycle: RosterLifecycle::Running,
                source_cursor: 4,
            }),
            link: RosterLink::Unreachable,
            path: None,
            last_seen_unix_ms: Some(60_000),
            gap: None,
            history_hole: None,
            stop: Some(RosterStop::Pending),
            hosted_here: false,
            coordinator: None,
            tools: None,
            best_effort_stop: false,
        };
        let wide = lines(std::slice::from_ref(&row), 100, 8);
        assert_eq!(wide.len(), 1);
        assert_eq!(
            wide[0].to_string(),
            "fox@worker  Running  Stop pending on worker  Unreachable (last seen 00:01:00 UTC)"
        );
        let narrow = lines(&[row], 20, 8);
        assert_eq!(narrow.len(), 1);
        assert!(narrow[0].width() <= 20);
        assert!(narrow[0].to_string().ends_with('…'));
    }
}
