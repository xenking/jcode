//! Read-only preflight for the Desktop process's macOS TCC grants.

use super::native::{capture_trusted as screen_recording_ok, probe_accessibility, trusted};
use anyhow::Result;
use jcode_tool_types::ToolOutput;
use serde_json::json;

fn yes_no(b: bool) -> &'static str {
    if b { "granted" } else { "NOT granted" }
}

pub(crate) const ACCESSIBILITY_STEP: &str = "On the Mac running Jcode Desktop, enable Jcode in System Settings > Privacy & Security > Accessibility.";
pub(crate) const SCREEN_RECORDING_STEP: &str = "On the Mac running Jcode Desktop, enable Jcode in System Settings > Privacy & Security > Screen & System Audio Recording.";

#[derive(Debug, PartialEq, Eq)]
enum Accessibility {
    Granted,
    NeedsRegrant,
    Unverified,
}

fn accessibility_status(ax_code: Option<i32>) -> Accessibility {
    match ax_code {
        Some(0) => Accessibility::Granted,
        Some(-25200 | -25211) => Accessibility::NeedsRegrant,
        _ => Accessibility::Unverified,
    }
}

/// Report status only.
pub fn check_permissions() -> Result<ToolOutput> {
    let ax_trusted = trusted();
    let ax_code = ax_trusted.then(probe_accessibility).flatten();
    let ax = if ax_trusted {
        accessibility_status(ax_code)
    } else {
        Accessibility::NeedsRegrant
    };
    let screen = screen_recording_ok();
    let swift = std::path::Path::new("/usr/bin/swift").exists();

    let ax_label = match ax {
        Accessibility::Granted => "granted",
        Accessibility::NeedsRegrant => "NOT granted",
        Accessibility::Unverified => "not verified",
    };
    let mut lines = vec![
        format!("Accessibility (input + AX control): {ax_label}"),
        format!(
            "Screen Recording (screenshots/OCR): {} (macOS preflight only, capture not tested)",
            yes_no(screen)
        ),
        format!(
            "Swift toolchain (for OCR):          {}",
            if swift { "present" } else { "missing" }
        ),
    ];
    match ax {
        Accessibility::Granted => {}
        Accessibility::NeedsRegrant => lines.push(ACCESSIBILITY_STEP.into()),
        Accessibility::Unverified => lines.push("Retry with an unlocked macOS desktop.".into()),
    }
    if !screen {
        lines.push(SCREEN_RECORDING_STEP.into());
    }
    Ok(ToolOutput::new(lines.join("\n")).with_metadata(json!({
        "accessibility": ax == Accessibility::Granted,
        "accessibility_ax_code": ax_code, "accessibility_trusted": ax_trusted,
        "screen_recording": screen, "swift": swift,
    })))
}

#[cfg(test)]
mod tests {
    use super::{Accessibility, accessibility_status};

    #[test]
    fn only_ax_success_grants_accessibility() {
        assert_eq!(accessibility_status(Some(0)), Accessibility::Granted);
        for code in [-25200, -25211] {
            assert_eq!(
                accessibility_status(Some(code)),
                Accessibility::NeedsRegrant
            );
        }
        for code in [Some(-25204), Some(-25212), None] {
            assert_eq!(accessibility_status(code), Accessibility::Unverified);
        }
    }
}
