use std::{collections::BTreeSet, fs, io, path::Path};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::super::wire::{
    DaemonId, OpId,
    roster::{SeatBinding, SeatEvent, SeatLifecycle},
};
use super::{
    bindings::{Binding, Role},
    projection::Checkpoint,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum StopIntent {
    Pending(OpId),
    Accepted,
    Refused(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Observed {
    pub checkpoint: Checkpoint,
    pub stop: Option<StopIntent>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Hosted {
    pub latest: Option<SeatEvent>,
    pub pending: Option<OpId>,
    #[serde(default)]
    pub claims: BTreeSet<OpId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) enum SeatRecord {
    Observe(Observed),
    Execute(Hosted),
}

#[derive(Serialize, Deserialize)]
struct BoundRecord {
    peer: DaemonId,
    binding: SeatBinding,
    record: SeatRecord,
}

impl SeatRecord {
    pub(super) fn open(dir: &Path, binding: &Binding) -> Result<Self> {
        let path = path(dir, binding);
        let file = match fs::read(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(match binding.role {
                    Role::Observe => Self::Observe(Observed::default()),
                    Role::Execute => Self::Execute(Hosted::default()),
                });
            }
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        let saved: BoundRecord =
            serde_json::from_slice(&file).with_context(|| format!("parse {}", path.display()))?;
        ensure!(
            saved.peer == binding.peer && saved.binding == binding.wire,
            "roster seat {} must get a new ID when reassigned",
            binding.wire.seat.0
        );
        ensure!(
            matches!(
                (&saved.record, binding.role),
                (Self::Observe(_), Role::Observe) | (Self::Execute(_), Role::Execute)
            ),
            "roster seat {} must get a new ID when changing roles",
            binding.wire.seat.0
        );
        Ok(saved.record)
    }

    pub(super) fn save(self, dir: &Path, binding: &Binding) -> Result<()> {
        crate::storage::write_json_secret(
            &path(dir, binding),
            &BoundRecord {
                peer: binding.peer,
                binding: binding.wire.clone(),
                record: self,
            },
        )
    }
}

impl Hosted {
    pub(super) fn phase(&mut self, lifecycle: SeatLifecycle) -> bool {
        if self.latest.is_some_and(|event| {
            event.lifecycle == lifecycle || matches!(event.lifecycle, SeatLifecycle::Stopped { .. })
        }) {
            return false;
        }
        let cursor = self
            .latest
            .map_or(super::super::wire::Cursor(1), |event| event.cursor.next());
        self.latest = Some(SeatEvent { cursor, lifecycle });
        true
    }
}

fn path(dir: &Path, binding: &Binding) -> std::path::PathBuf {
    dir.join("roster-state")
        .join(format!("{}.json", binding.wire.seat.0))
}
