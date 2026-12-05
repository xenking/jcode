use super::ToolContext;
use super::interactive::{self, AskRequest};
use crate::protocol::{ApprovalChoice, AskKind, AskOption, AskQuestion, ToolApproval};
use anyhow::Result;
use std::time::{Duration, Instant};

pub(crate) async fn require(
    ctx: &ToolContext,
    command: &str,
    reason: &str,
    justification: &str,
) -> Result<()> {
    let info = interactive::spawn_info(&ctx.session_id).await;
    let worker = (!info.ancestors.is_empty())
        .then(|| interactive::worker_name(&ctx.session_id, info.label.as_deref()));
    let choices = vec![ApprovalChoice::Deny, ApprovalChoice::AllowOnce];
    let cwd = ctx
        .working_dir
        .as_ref()
        .map(|dir| dir.display().to_string());
    let arguments = serde_json::json!({
        "command": command,
        "cwd": cwd,
        "hook reason": reason,
        "agent justification": justification,
    });
    let question = AskQuestion {
        question: format!("Allow this guarded bash call once? {arguments}"),
        header: Some("Hook approval".into()),
        options: choices
            .iter()
            .map(|choice| AskOption {
                label: choice.label().into(),
                description: None,
            })
            .collect(),
        multi_select: false,
        allow_other: false,
        approval: Some(ToolApproval {
            server: "pre_tool hook".into(),
            tool: "bash".into(),
            arguments,
            worker,
            choices,
        }),
    };
    let started = Instant::now();
    let response = interactive::ask(AskRequest {
        requester: ctx.session_id.clone(),
        call: format!("hook-approval-{}", uuid::Uuid::new_v4()),
        questions: vec![question],
        kind: AskKind::HookApproval,
        chain: Some(info.ancestors),
        direct: None,
        attach_wait: Some(Duration::from_secs(30)),
        parks_turn: true,
    })
    .await;
    let _ = super::mcp_approval::HUMAN_WAIT.try_with(|clock| clock.add(started.elapsed()));
    let response = response.map_err(|error| {
        anyhow::anyhow!("The guarded bash command did not run: no owner approval ({error}).")
    })?;
    if matches!(response.answers.as_deref(), Some([answer]) if answer.other.is_none() && answer.selected == [ApprovalChoice::AllowOnce.label()])
    {
        return Ok(());
    }
    anyhow::bail!(
        "The guarded bash command was not approved and did not run. Do not retry it unless the owner asks."
    );
}
