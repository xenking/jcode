//! Conversions between local cards and the wire, the origin label R shows,
//! and timing events for the live measurement.

use anyhow::{Context, Result};
use jcode_federation_types::approval::{
    ApprovalClass, ApprovalOption, ApprovalPayload, ApprovalQuestion, ApprovalTool,
};
use jcode_federation_types::{DaemonId, SeatId};
use std::{fs, path::Path};

use super::super::Links;
use crate::protocol::{ApprovalChoice, AskKind, AskOption, AskQuestion, ToolApproval};

pub(super) fn class_of(kind: AskKind) -> Option<ApprovalClass> {
    match kind {
        AskKind::Question => Some(ApprovalClass::Question),
        AskKind::McpApproval => Some(ApprovalClass::McpApproval),
        AskKind::WorkerMcpApproval => Some(ApprovalClass::WorkerMcpApproval),
        AskKind::HookApproval => Some(ApprovalClass::HookApproval),
        AskKind::ComputerUse => Some(ApprovalClass::ComputerUse),
        AskKind::PremiumSpawn | AskKind::ColdWake => None,
    }
}

pub(super) fn kind_of(class: ApprovalClass) -> AskKind {
    match class {
        ApprovalClass::Question => AskKind::Question,
        ApprovalClass::McpApproval => AskKind::McpApproval,
        ApprovalClass::WorkerMcpApproval => AskKind::WorkerMcpApproval,
        ApprovalClass::HookApproval => AskKind::HookApproval,
        ApprovalClass::ComputerUse => AskKind::ComputerUse,
    }
}

fn wire_question(question: &AskQuestion) -> Result<ApprovalQuestion> {
    let approval = question.approval.as_ref().map(|tool| ApprovalTool {
        server: tool.server.clone(),
        tool: tool.tool.clone(),
        arguments: tool.arguments.clone(),
        worker: tool.worker.clone(),
        choices: tool
            .choices
            .iter()
            .map(|choice| choice.label().to_owned())
            .collect(),
    });
    Ok(ApprovalQuestion {
        question: question.question.clone(),
        header: question.header.clone(),
        options: question
            .options
            .iter()
            .map(|option| ApprovalOption {
                label: option.label.clone(),
                description: option.description.clone(),
            })
            .collect(),
        multi_select: question.multi_select,
        allow_other: question.allow_other,
        approval,
    })
}

fn local_question(question: &ApprovalQuestion) -> Result<AskQuestion> {
    let approval = match &question.approval {
        Some(tool) => {
            let mut choices = Vec::with_capacity(tool.choices.len());
            for label in &tool.choices {
                let choice = ApprovalChoice::from_label(label)
                    .with_context(|| format!("unknown approval choice {label:?}"))?;
                choices.push(choice);
            }
            Some(ToolApproval {
                server: tool.server.clone(),
                tool: tool.tool.clone(),
                arguments: tool.arguments.clone(),
                worker: tool.worker.clone(),
                choices,
            })
        }
        None => None,
    };
    Ok(AskQuestion {
        question: question.question.clone(),
        header: question.header.clone(),
        options: question
            .options
            .iter()
            .map(|option| AskOption {
                label: option.label.clone(),
                description: option.description.clone(),
            })
            .collect(),
        multi_select: question.multi_select,
        allow_other: question.allow_other,
        approval,
    })
}

pub(super) fn payload_of(
    questions: &[AskQuestion],
    body: Option<&serde_json::Value>,
) -> Result<ApprovalPayload> {
    // Tool arguments already ride inside each question's tool approval; do
    // not serialize them a second time at the payload top level.
    Ok(ApprovalPayload {
        questions: questions
            .iter()
            .map(wire_question)
            .collect::<Result<Vec<_>>>()?,
        body: body.cloned(),
        arguments: serde_json::Value::Null,
    })
}

pub(super) fn local_questions(payload: &ApprovalPayload, origin: &str) -> Result<Vec<AskQuestion>> {
    let mut questions = payload
        .questions
        .iter()
        .map(local_question)
        .collect::<Result<Vec<_>>>()?;
    if let Some(first) = questions.first_mut() {
        first.question = format!("{origin} {}", first.question);
    }
    Ok(questions)
}

const MAX_NAME_CHARS: usize = 64;
const PEER_SHORT_CHARS: usize = 8;

/// Short form of an authenticated peer ID for card chrome.
pub(super) fn short_peer(peer: DaemonId) -> String {
    peer.to_string().chars().take(PEER_SHORT_CHARS).collect()
}

/// One-line card text for an untrusted name: no control characters or
/// brackets, collapsed whitespace, at most 64 characters.
fn display_field(raw: &str) -> String {
    let mut out = String::new();
    let mut space = false;
    for ch in raw.chars() {
        let mapped = if ch.is_control() || matches!(ch, '[' | ']') {
            ' '
        } else {
            ch
        };
        if mapped.is_whitespace() {
            space = !out.is_empty();
            continue;
        }
        if space {
            out.push(' ');
            space = false;
        }
        out.push(mapped);
    }
    let truncated: String = out.chars().take(MAX_NAME_CHARS).collect();
    let trimmed = truncated.trim_end();
    if trimmed.is_empty() {
        "unknown".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// How a card names a peer: this host's name or the self-reported hint,
/// always with the authenticated peer ID.
pub(super) fn host_text(peer: DaemonId, own_name: Option<&str>, self_reported: &str) -> String {
    let short = short_peer(peer);
    match own_name {
        Some(name) => format!("{} (peer {short})", display_field(name)),
        None => {
            let reported = display_field(self_reported);
            format!("peer {short} (self-reported {reported})")
        }
    }
}

/// Card origin prefix and requester label built from the authenticated peer.
pub(super) fn origin(
    seat: SeatId,
    peer: DaemonId,
    own_name: Option<&str>,
    self_reported: &str,
) -> (String, String) {
    let host = host_text(peer, own_name, self_reported);
    (
        format!("[remote seat {} on {host}]", seat.0),
        format!("seat {} on {host}", seat.0),
    )
}

/// This host's own name for a peer from `$JCODE_HOME/iroh/peers`.
pub(super) fn peers_name(home: &Path, peer: DaemonId) -> Option<String> {
    let text = match fs::read_to_string(home.join("iroh").join("peers")) {
        Ok(text) => text,
        Err(_) => return None,
    };
    let wanted = peer.to_string();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((id, rest)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        if id != wanted {
            continue;
        }
        let rest = rest.trim_start();
        let label = match rest.strip_prefix("role=") {
            Some(tagged) => tagged
                .split_once(char::is_whitespace)
                .map_or("", |(_, label)| label.trim()),
            None => rest.trim(),
        };
        if !label.is_empty() && !label.chars().any(char::is_control) {
            return Some(display_field(label));
        }
    }
    None
}

/// This host's own name for a peer from its links, else its peers file.
pub(super) fn peer_label(home: &Path, peer: DaemonId) -> Option<String> {
    let links = match Links::load(&home.join("federation").join("links")) {
        Ok(links) => links,
        Err(error) => {
            crate::logging::warn(&format!("federation links unreadable: {error:#}"));
            return peers_name(home, peer);
        }
    };
    links
        .name_for_daemon(peer)
        .or_else(|| peers_name(home, peer))
}

/// Display name of this host, for the card's origin line only.
pub(super) fn host_label() -> String {
    if let Ok(label) = jcode_env::var("JCODE_FEDERATION_HOST_LABEL")
        && !label.trim().is_empty()
    {
        return label.trim().to_owned();
    }
    let output = match jcode_env::command("hostname").output() {
        Ok(output) => output,
        Err(error) => {
            crate::logging::warn(&format!("hostname command failed: {error}"));
            return "unknown-host".to_owned();
        }
    };
    let name = match String::from_utf8(output.stdout) {
        Ok(name) => name,
        Err(error) => {
            crate::logging::warn(&format!("hostname was not UTF-8: {error}"));
            return "unknown-host".to_owned();
        }
    };
    name.split('.')
        .next()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("unknown-host")
        .to_owned()
}

pub(super) fn timing(
    phase: &str,
    approval: jcode_federation_types::approval::ApprovalId,
    extra: &[(&str, String)],
) {
    let mut fields = vec![
        ("phase", phase.to_owned()),
        ("approval", approval.to_string()),
        ("unix_ms", super::store::now_ms().to_string()),
    ];
    fields.extend(extra.iter().map(|(key, value)| (*key, value.clone())));
    crate::logging::event_info("FEDERATION_APPROVAL", fields);
}

#[cfg(test)]
mod tests {
    use super::*;
    use jcode_federation_types::OpId;

    fn seat() -> SeatId {
        SeatId(OpId::from_bytes([7; 16]))
    }

    #[test]
    fn origin_uses_own_name_and_authenticated_peer_without_the_reported_host() {
        let peer = DaemonId::from_bytes([0x11; 32]);
        let (origin, label) = origin(seat(), peer, Some("ai-core"), "evil-host");
        assert_eq!(
            origin,
            format!("[remote seat {} on ai-core (peer 11111111)]", seat().0)
        );
        assert_eq!(
            label,
            format!("seat {} on ai-core (peer 11111111)", seat().0)
        );
        assert!(!origin.contains("evil-host"));
        assert!(!label.contains("evil-host"));
    }

    #[test]
    fn self_reported_name_is_one_clean_line_at_most_64_characters() {
        let peer = DaemonId::from_bytes([0x11; 32]);
        let long = format!("evil]\nline [\u{7}] {}", "x".repeat(100));
        let (origin, label) = origin(seat(), peer, None, &long);
        assert!(origin.starts_with(&format!(
            "[remote seat {} on peer 11111111 (self-reported ",
            seat().0
        )));
        assert!(origin.ends_with(")]"));
        assert!(label.starts_with(&format!(
            "seat {} on peer 11111111 (self-reported ",
            seat().0
        )));
        assert!(!origin.contains('\n') && !label.contains('\n'));
        assert!(!origin.contains('\u{7}') && !label.contains('\u{7}'));
        let reported = origin
            .strip_prefix(&format!(
                "[remote seat {} on peer 11111111 (self-reported ",
                seat().0
            ))
            .unwrap()
            .strip_suffix(")]")
            .unwrap();
        assert!(!reported.contains('[') && !reported.contains(']'));
        assert!(reported.chars().count() <= 64, "{reported:?}");
        assert!(reported.contains("evil line"));
    }

    #[test]
    fn peers_file_name_uses_the_authenticated_peer_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("iroh")).unwrap();
        let peer = DaemonId::from_bytes([0x11; 32]);
        std::fs::write(
            dir.path().join("iroh").join("peers"),
            format!("{} role=daemon f4c-peer\n", peer),
        )
        .unwrap();
        assert_eq!(peers_name(dir.path(), peer).as_deref(), Some("f4c-peer"));
        assert_eq!(
            peers_name(dir.path(), DaemonId::from_bytes([0x22; 32])),
            None
        );
    }
}
