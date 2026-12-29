//! Versioned local Desktop control protocol. This is separate from the harness
//! API: requests are handled by the Desktop UI, not by the agent runtime.
use serde::{Deserialize, Serialize};

pub const DESKTOP_CONTROL_VERSION: u32 = 1;
/// Local Unix listener only, followed by the verified daemon PID and generation.
/// A client must authenticate the bridge peer before trusting its report.
pub const LOCAL_SESSION_DAEMON_PREFIX: &str = "local_session_daemon_v1=";
pub const COMPUTER_USE_TIMEOUT_SECS: u64 = 180;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DesktopRequest {
    pub v: u32,
    #[serde(flatten)]
    pub action: DesktopAction,
}

/// Every operation except discovery identifies its intended target explicitly.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum DesktopAction {
    List {},
    ComputerTarget {
        session_id: String,
    },
    // Older daemons and Desktops must fail closed instead of using the modal.
    #[serde(rename = "computer_use_with_consent")]
    ComputerUse {
        target: DesktopTarget,
        input: serde_json::Value,
        /// New brokers distinguish the execution acknowledgement from the result.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        report_progress: bool,
    },
    OpenSession {
        session_id: String,
        destination: OpenDestination,
    },
    State {
        target: DesktopTarget,
    },
    Focus {
        target: DesktopTarget,
        #[serde(default)]
        allow_user_window: bool,
    },
    Reveal {
        target: DesktopTarget,
        row: RevealRow,
    },
    Click {
        target: DesktopTarget,
        selector: String,
        #[serde(default)]
        allow_user_window: bool,
    },
    SetComposer {
        target: DesktopTarget,
        text: String,
        #[serde(default)]
        allow_user_window: bool,
    },
    Send {
        target: DesktopTarget,
        #[serde(default)]
        allow_user_window: bool,
    },
    PressKey {
        target: DesktopTarget,
        key: String,
        #[serde(default)]
        allow_user_window: bool,
    },
    Search {
        target: DesktopTarget,
        query: String,
        #[serde(default)]
        allow_user_window: bool,
    },
    ExpandTool {
        target: DesktopTarget,
        selector: String,
        #[serde(default)]
        allow_user_window: bool,
    },
    Render {
        target: DesktopTarget,
        selector: Option<String>,
        path: String,
    },
    WaitFor {
        target: DesktopTarget,
        condition: WaitCondition,
        timeout_ms: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RevealRow {
    /// Inclusive zero-based indices into the panel's loaded transcript items.
    Index {
        index: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        end_index: Option<usize>,
    },
    /// A unique, case-sensitive substring of a loaded transcript message.
    Text { text: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OpenDestination {
    NewWindow,
    BackgroundPanel {
        window_id: String,
        /// One-based workspace number as the user sees it. Absent means the
        /// window's active workspace. A workspace that does not exist yet is
        /// created empty. The window's active workspace, focus and visibility
        /// never change.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<usize>,
    },
}

/// Both IDs are required, so a stale panel cannot silently target a different session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DesktopTarget {
    pub window_id: String,
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WaitCondition {
    SelectorVisible { selector: String },
    TextContains { text: String },
    SessionIdle {},
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DesktopResponse {
    Ok { result: serde_json::Value },
    Error { code: String, message: String },
}

/// A ComputerUse connection may ask for consent before its final response.
/// Only the daemon may reply, on that same connection, with a ComputerConsentDecision.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ComputerUseFrame {
    Consent { consent: ComputerConsent },
    Executing { executing: () },
    Response(DesktopResponse),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComputerConsent {
    pub mac: String,
    pub session_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComputerConsentDecision {
    AllowForSession,
    Deny,
    NotNow,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computer_execution_progress_requires_opt_in() {
        let legacy = serde_json::json!({
            "v": DESKTOP_CONTROL_VERSION,
            "action": "computer_use_with_consent",
            "target": {"window_id": "w", "session_id": "s"},
            "input": {"action": "check_permissions"}
        });
        let request: DesktopRequest = serde_json::from_value(legacy.clone()).unwrap();
        assert!(matches!(
            request.action,
            DesktopAction::ComputerUse {
                report_progress: false,
                ..
            }
        ));
        assert_eq!(serde_json::to_value(request).unwrap(), legacy);
    }

    #[test]
    fn focus_and_reveal_have_explicit_targets() {
        for action in [
            serde_json::json!({"action":"focus", "allow_user_window": true}),
            serde_json::json!({"action":"reveal", "row":{"kind":"index", "index":0, "end_index":2}}),
            serde_json::json!({"action":"reveal", "row":{"kind":"text", "text":"answer"}}),
        ] {
            let mut request = action;
            request["v"] = 1.into();
            assert!(serde_json::from_value::<DesktopRequest>(request.clone()).is_err());
            request["target"] = serde_json::json!({"window_id":"w", "session_id":"s"});
            let parsed: DesktopRequest = serde_json::from_value(request.clone()).unwrap();
            assert_eq!(serde_json::to_value(parsed).unwrap(), request);
        }
    }

    #[test]
    fn target_and_opt_in_are_explicit() {
        let request: DesktopRequest = serde_json::from_value(serde_json::json!({
            "v": 1, "action": "set_composer", "target": {"window_id": "w", "session_id": "s"}, "text": "hello"
        })).unwrap();
        assert!(matches!(
            request.action,
            DesktopAction::SetComposer {
                allow_user_window: false,
                ..
            }
        ));
        assert!(
            serde_json::from_value::<DesktopRequest>(serde_json::json!({
                "v": 1, "action": "set_composer", "text": "hello"
            }))
            .is_err()
        );
    }

    #[test]
    fn background_panel_workspace_is_optional_and_round_trips() {
        let legacy: OpenDestination =
            serde_json::from_value(serde_json::json!({"background_panel":{"window_id":"w"}}))
                .unwrap();
        assert_eq!(
            legacy,
            OpenDestination::BackgroundPanel {
                window_id: "w".into(),
                workspace: None
            }
        );
        assert_eq!(
            serde_json::to_value(&legacy).unwrap(),
            serde_json::json!({"background_panel":{"window_id":"w"}})
        );
        let chosen = serde_json::json!({"background_panel":{"window_id":"w","workspace":4}});
        let parsed: OpenDestination = serde_json::from_value(chosen.clone()).unwrap();
        assert_eq!(
            parsed,
            OpenDestination::BackgroundPanel {
                window_id: "w".into(),
                workspace: Some(4)
            }
        );
        assert_eq!(serde_json::to_value(parsed).unwrap(), chosen);
    }
}
