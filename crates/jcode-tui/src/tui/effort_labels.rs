//! Display labels for reasoning-effort levels, shared by the picker, status line and cards.

pub(crate) fn effort_display_label(effort: &str) -> &str {
    effort_display_label_with_root(effort, crate::prompt::swarm_root_reasoning_effort(effort))
}

// Keep finite, validated effort labels static so autocomplete can share them
// without allocations or leaking dynamically formatted strings.
pub(crate) fn effort_display_label_with_root<'a>(effort: &'a str, root: Option<&str>) -> &'a str {
    macro_rules! swarm_label {
        ($mode:literal, $detail:literal) => {
            match root.unwrap_or("low") {
                "none" => concat!($mode, " (None + ", $detail, ") [Beta]"),
                "minimal" => concat!($mode, " (Minimal + ", $detail, ") [Beta]"),
                "low" => concat!($mode, " (Low + ", $detail, ") [Beta]"),
                "medium" => concat!($mode, " (Medium + ", $detail, ") [Beta]"),
                "high" => concat!($mode, " (High + ", $detail, ") [Beta]"),
                "xhigh" => concat!($mode, " (xHigh + ", $detail, ") [Beta]"),
                _ => concat!($mode, " (Max + ", $detail, ") [Beta]"),
            }
        };
    }
    match effort {
        "swarm" => swarm_label!("Swarm", "parallel agents"),
        "max" => "Max",
        "xhigh" => "xHigh",
        "persistent" => "Persistent (up to 24h)",
        "high" => "High",
        "medium" => "Medium",
        "low" => "Low",
        "none" => "None",
        other => other,
    }
}

/// Menu and notice label for an effort rung: the ramp glyph (the ladder every
/// surface draws) plus the level name, because a TUI row and a one-line notice
/// have no hover to carry the name. Static, so autocomplete can share it.
pub(crate) fn effort_menu_label(effort: &'static str) -> &'static str {
    match effort {
        "none" => "⦸ None",
        "minimal" => "○ Minimal",
        "low" => "✧ Low",
        "medium" => "✦ Medium",
        "high" => "✶ High",
        "xhigh" => "✷ xHigh",
        "max" => "✹ Max",
        other => effort_display_label(other),
    }
}

/// [`effort_menu_label`] for copy whose level is known only at runtime (the
/// provider's current effort), where a static table cannot reach.
pub(crate) fn effort_glyph_label(effort: &str) -> String {
    match jcode_provider_core::reasoning_effort_glyph(effort) {
        Some(glyph) => format!("{glyph} {}", effort_display_label(effort)),
        None => effort_display_label(effort).to_string(),
    }
}

/// Glyph alone, for compact chrome (status line, cards, badges). Modes keep
/// their word because a glyph would claim a rung they do not have.
pub(crate) fn effort_compact(effort: &str) -> String {
    match jcode_provider_core::reasoning_effort_glyph(effort) {
        Some(glyph) => glyph.to_string(),
        None => effort_display_label(effort).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    const RUNGS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

    /// The static menu labels cannot call the provider-core table, so pin them
    /// to it: a glyph change in one place must not leave the other behind.
    #[test]
    fn menu_labels_lead_with_the_canonical_glyph() {
        for rung in RUNGS {
            let glyph =
                jcode_provider_core::reasoning_effort_glyph(rung).expect("rung has a glyph");
            let label = effort_menu_label(rung);
            assert!(label.starts_with(&format!("{glyph} ")), "{rung}: {label}");
        }
    }

    /// Spark marks for low..max, exactly as approved: one scalar each, no
    /// variation selector, and one terminal cell so status-line and picker
    /// alignment keeps working.
    #[test]
    fn spark_glyphs_are_single_cell() {
        let spark = ["low", "medium", "high", "xhigh", "max"].map(|rung| {
            jcode_provider_core::reasoning_effort_glyph(rung).expect("rung has a glyph")
        });
        assert_eq!(
            spark,
            ["\u{2727}", "\u{2726}", "\u{2736}", "\u{2737}", "\u{2739}"]
        );
        for rung in RUNGS {
            let glyph =
                jcode_provider_core::reasoning_effort_glyph(rung).expect("rung has a glyph");
            assert_eq!(glyph.chars().count(), 1, "{rung}: {glyph:?}");
            assert_eq!(glyph.width(), 1, "{rung}: {glyph:?}");
            assert_eq!(effort_compact(rung).width(), 1, "{rung}");
        }
    }
}
