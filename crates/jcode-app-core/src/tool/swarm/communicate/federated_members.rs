use super::{AgentInfo, Result, ToolContext, ToolOutput, budget, format_members};
use crate::protocol::swarm_roster::RosterRow;

pub(super) fn format(
    ctx: &ToolContext,
    members: &[AgentInfo],
    federated: &[RosterRow],
) -> Result<ToolOutput> {
    let mut summary = if members.is_empty() && !federated.is_empty() {
        String::new()
    } else {
        format_members(ctx, members).output
    };
    if !federated.is_empty() {
        if !summary.is_empty() {
            summary.push_str("\n\n");
        }
        summary.push_str("Federated seats:\n");
        for row in federated {
            summary.push_str(&serde_json::to_string(row)?);
            summary.push('\n');
        }
    }
    Ok(budget::with_status(
        summary,
        members.iter().map(|member| member.session_id.as_str()),
    ))
}
