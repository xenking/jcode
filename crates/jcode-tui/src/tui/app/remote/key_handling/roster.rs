use crate::protocol::swarm_roster::RosterRow;

pub(super) fn stop_target<'a>(
    input: &str,
    rows: &'a [RosterRow],
) -> Option<Result<&'a str, String>> {
    let address = input.strip_prefix("/swarm stop ")?.trim();
    Some(
        rows.iter()
            .find(|row| row.address == address)
            .map(|row| row.seat_id.as_str())
            .ok_or_else(|| format!("No roster seat named {address}")),
    )
}
