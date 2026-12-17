use crate::protocol::swarm_roster::RosterRow;

pub(super) fn append(summary: &mut String, rows: &[RosterRow]) -> serde_json::Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    if !summary.is_empty() {
        summary.push_str("\n\n");
    }
    summary.push_str("Federated seats:\n");
    for row in rows {
        summary.push_str(&serde_json::to_string(row)?);
        summary.push('\n');
    }
    Ok(())
}
