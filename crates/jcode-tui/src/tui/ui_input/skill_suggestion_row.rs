//! The one-row skill suggestion above the status line.

use super::*;

/// Height of the suggestion row: one row while a suggestion is pending.
pub(in super::super) fn skill_suggestion_height(app: &dyn TuiState) -> u16 {
    u16::from(app.skill_suggestion().is_some())
}

/// The suggestion row fitted to `width` display cells. The key hint stays
/// whole; the reason is cut with an ellipsis first.
pub(crate) fn skill_suggestion_line(
    suggestion: &crate::protocol::SkillSuggestion,
    focused: bool,
    width: usize,
) -> Line<'static> {
    let flat = |text: &str| text.replace(['\r', '\n', '\t'], " ");
    let hint = if focused {
        "  ⏎ run · d dismiss · m mute · esc"
    } else {
        "  alt+s"
    };
    let kind = if suggestion.is_mode { "mode" } else { "skill" };
    let mut body = vec![
        Span::styled("✦ try ", Style::default().fg(dim_color())),
        Span::styled(
            format!("/{}", flat(&suggestion.skill)),
            Style::default()
                .fg(accent_color())
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" {kind}"), Style::default().fg(dim_color())),
    ];
    if !suggestion.reason.trim().is_empty() {
        body.push(Span::styled(
            format!(" · {}", flat(suggestion.reason.trim())),
            Style::default().fg(dim_color()),
        ));
    }
    let hint_width = unicode_width::UnicodeWidthStr::width(hint);
    let body = Line::from(body);
    if width <= hint_width + 8 {
        return jcode_tui_render::truncate_line_with_ellipsis_to_width(&body, width);
    }
    let mut line =
        jcode_tui_render::truncate_line_with_ellipsis_to_width(&body, width - hint_width);
    let hint_style = if focused {
        Style::default().fg(accent_color())
    } else {
        Style::default().fg(dim_color())
    };
    line.spans.push(Span::styled(hint, hint_style));
    line
}

pub(in super::super) fn draw_skill_suggestion(frame: &mut Frame, app: &dyn TuiState, area: Rect) {
    let Some((suggestion, focused)) = app.skill_suggestion() else {
        return;
    };
    let line = skill_suggestion_line(&suggestion, focused, usize::from(area.width));
    frame.render_widget(Paragraph::new(line), area);
}

/// ` › <icon> <label>` for the active mode's state, or empty.
pub(super) fn mode_state_suffix(app: &dyn TuiState) -> String {
    let Some(state) = app.active_mode_state() else {
        return String::new();
    };
    let label = state.label.replace(['\r', '\n', '\t'], " ");
    match state
        .icon
        .as_deref()
        .map(str::trim)
        .filter(|icon| !icon.is_empty())
    {
        Some(icon) => format!(" › {icon} {label}"),
        None => format!(" › {label}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn suggestion() -> crate::protocol::SkillSuggestion {
        crate::protocol::SkillSuggestion {
            id: "sug-1".into(),
            skill: "review-helper".into(),
            reason: "The change is ready\nfor review before merging.".into(),
            is_mode: false,
        }
    }

    #[test]
    fn suggestion_row_never_wraps_and_keeps_the_key_hint() {
        for width in [6, 12, 20, 40, 120] {
            for focused in [false, true] {
                let line = skill_suggestion_line(&suggestion(), focused, width);
                assert!(line.width() <= width, "width {width}: {line:?}");
                let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                assert!(!text.contains('\n'));
                if width >= 60 {
                    let hint = if focused { "esc" } else { "alt+s" };
                    assert!(text.ends_with(hint), "width {width}: {text}");
                }
            }
        }
        let wide = skill_suggestion_line(&suggestion(), false, 120);
        let text: String = wide.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(
            text,
            "✦ try /review-helper skill · The change is ready for review before merging.  alt+s"
        );
    }
}
