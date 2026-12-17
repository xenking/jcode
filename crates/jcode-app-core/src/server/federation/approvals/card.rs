//! Conversions between local cards and the wire, the origin label R shows,
//! and timing events for the live measurement.

use anyhow::{Context, Result, bail};
use jcode_federation_types::approval::{
    ApprovalClass, ApprovalOption, ApprovalPayload, ApprovalQuestion, ApprovalTool,
};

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
    let approval = match &question.approval {
        Some(tool) => Some(ApprovalTool {
            server: tool.server.clone(),
            tool: tool.tool.clone(),
            arguments: tool.arguments.clone(),
            worker: tool.worker.clone(),
            choices: tool
                .choices
                .iter()
                .map(|choice| choice.label().to_owned())
                .collect(),
        }),
        None => None,
    };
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
    let arguments = questions
        .iter()
        .find_map(|question| {
            question
                .approval
                .as_ref()
                .map(|tool| tool.arguments.clone())
        })
        .unwrap_or(serde_json::Value::Null);
    Ok(ApprovalPayload {
        questions: questions
            .iter()
            .map(wire_question)
            .collect::<Result<Vec<_>>>()?,
        body: body.cloned(),
        arguments,
    })
}

pub(super) fn local_questions(
    payload: &ApprovalPayload,
    seat: jcode_federation_types::SeatId,
    origin_host: &str,
) -> Result<Vec<AskQuestion>> {
    let origin = format!("[remote seat {} on {origin_host}]", seat.0);
    let mut questions = payload
        .questions
        .iter()
        .map(local_question)
        .collect::<Result<Vec<_>>>()?;
    let Some(first) = questions.first_mut() else {
        bail!("a remote approval card needs at least one question");
    };
    first.question = format!("{origin} {}", first.question);
    Ok(questions)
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
