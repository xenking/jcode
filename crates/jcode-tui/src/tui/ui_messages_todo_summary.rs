use super::*;

pub(super) fn todo_warning_color() -> Color {
    rgb(225, 180, 80)
}

pub(super) fn todo_failure_color() -> Color {
    rgb(225, 105, 105)
}

/// Kept separate from the lane rows so the completion age stays on the last
/// lane. The historical snapshot, not the current session, owns this list.
pub(super) fn push_future_directions(
    lines: &mut Vec<Line<'static>>,
    directions: &[crate::todo::FutureDirection],
    base_indent: &str,
    inner_width: usize,
) {
    use crate::todo::IntentRelevance;
    use jcode_tui_style::theme::{header_icon_color, info_color};

    if directions.is_empty() {
        return;
    }
    lines.push(todo_card_line(
        vec![Span::styled(
            "Future directions",
            Style::default().fg(header_icon_color()).bold(),
        )],
        base_indent,
        inner_width,
    ));
    let row = Style::default().fg(info_color());
    let column = directions
        .iter()
        .map(|d| d.relevance.as_str().width())
        .max()
        .unwrap_or(0);
    let compact = inner_width < column + 12;
    for direction in directions {
        // Status and relevance are independent: a necessary item can be
        // promoted or held, but its badge should look the same either way.
        let dot = if direction.promoted_in.is_some() {
            Span::styled("● ", row)
        } else if direction.relevance.actionable() {
            Span::styled("◌ ", Style::default().fg(todo_warning_color()))
        } else {
            Span::styled("○ ", row)
        };
        let color = match direction.relevance {
            IntentRelevance::Requested => todo_failure_color(),
            IntentRelevance::Necessary => rgb(245, 150, 65),
            IntentRelevance::Related => rgb(235, 210, 85),
            IntentRelevance::Optional => rgb(105, 205, 120),
        };
        let label = direction.relevance.as_str();
        let badge = if compact {
            format!("{label} ")
        } else {
            format!("[{label}]{}", " ".repeat(column - label.width() + 2))
        };
        let name = direction
            .name
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        lines.push(todo_card_line(
            vec![
                dot,
                Span::styled(badge, Style::default().fg(color).bold()),
                Span::styled(name, row),
            ],
            base_indent,
            inner_width,
        ));
    }
}

pub(super) fn todo_card_line(
    spans: Vec<Span<'static>>,
    base_indent: &str,
    inner_width: usize,
) -> Line<'static> {
    let mut prefixed = vec![Span::raw(base_indent.to_string())];
    prefixed.extend(spans);
    super::super::truncate_line_with_ellipsis_to_width(
        &Line::from(prefixed),
        inner_width.saturating_add(base_indent.width()),
    )
}
