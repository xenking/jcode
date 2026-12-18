use std::{collections::BTreeMap, fs, io, path::Path};

use anyhow::{Context, Result, bail, ensure};

use super::super::{
    RemoteAddress,
    wire::{DaemonId, SeatId, SessionKey, roster::SeatBinding},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Observe,
    Execute,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Binding {
    pub role: Role,
    pub peer: DaemonId,
    pub address: RemoteAddress,
    pub wire: SeatBinding,
    pub local_viewer: SessionKey,
    pub tools: Option<Vec<String>>,
}

pub(super) fn read(path: &Path) -> Result<BTreeMap<SeatId, Binding>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    parse(&text).with_context(|| format!("parse {}", path.display()))
}

fn parse(text: &str) -> Result<BTreeMap<SeatId, Binding>> {
    let mut bindings = BTreeMap::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let binding = parse_line(line).with_context(|| format!("line {}", index + 1))?;
        ensure!(
            !bindings.values().any(|other: &Binding| {
                (binding.role == Role::Execute
                    && other.role == Role::Execute
                    && other.wire.executor == binding.wire.executor)
                    || (binding.role == Role::Observe
                        && other.role == Role::Observe
                        && other.address == binding.address
                        && other.wire.coordinator == binding.wire.coordinator)
            }),
            "duplicate roster target on line {}",
            index + 1
        );
        ensure!(
            bindings.insert(binding.wire.seat, binding).is_none(),
            "duplicate seat ID on line {}",
            index + 1
        );
    }
    Ok(bindings)
}

fn parse_line(line: &str) -> Result<Binding> {
    let fields: Vec<_> = line.split_whitespace().collect();
    let [role, seat, coordinator, executor, peer, address, ..] = fields[..] else {
        bail!(
            "expected <observe|execute> <seat> <coordinator-session> <executor-session> <peer-id> <name@peer> [owner-session]"
        );
    };
    let role = match role {
        "observe" => Role::Observe,
        "execute" => Role::Execute,
        _ => bail!("unknown roster role {role:?}"),
    };
    let mut tools = None;
    let mut owner = None;
    for token in &fields[6..] {
        if let Some(raw) = token.strip_prefix("tools=") {
            ensure!(tools.is_none(), "duplicate tools on roster line");
            tools = Some(
                serde_json::from_str::<Vec<String>>(raw)
                    .with_context(|| format!("parse tools={raw}"))?,
            );
            continue;
        }
        ensure!(
            role == Role::Execute,
            "only execute bindings can name one local owner session"
        );
        ensure!(
            owner.is_none(),
            "only execute bindings can name one local owner session"
        );
        owner = Some(*token);
    }
    let viewer = match (role, owner) {
        (Role::Observe, None) => coordinator,
        (Role::Execute, None) => executor,
        (Role::Execute, Some(owner)) => owner,
        (Role::Observe, Some(_)) => {
            bail!("only execute bindings can name one local owner session")
        }
    };
    Ok(Binding {
        role,
        peer: peer.parse()?,
        address: address.parse()?,
        local_viewer: viewer.parse()?,
        tools,
        wire: SeatBinding {
            seat: SeatId(seat.parse()?),
            coordinator: coordinator.parse()?,
            executor: executor.parse()?,
        },
    })
}
