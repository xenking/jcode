//! Upstream slash commands this fork does not expose.

const HIDDEN_NAMES: &[&str] = &[
    "fast-release",
    "fast-macos-release",
    "remote-release",
    "merge-remote-release",
    "cut-release",
    "commit-push-release",
    "update-rehearsal",
    "update-sim",
    "subscribe",
    "subscription",
    "hosted",
    "support",
    "wrapped",
    "feedback",
    "telemetry",
    "onboarding-preview",
    "onboarding-sim",
    "provider-test-coverage",
    "model-status",
    "debug-visual",
    "screenshot-mode",
    "compact-notifications",
    "show-agentgrep-output",
    "tool-call-details",
    "thinking-display",
    "thinking",
    "reasoning",
];

pub(super) fn hides_name(name: &str) -> bool {
    HIDDEN_NAMES.contains(&name)
}

pub(super) fn hidden_command(input: &str) -> Option<&str> {
    let token = input.split_whitespace().next()?;
    hides_name(token.strip_prefix('/')?).then_some(token)
}
