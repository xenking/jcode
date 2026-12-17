use std::collections::VecDeque;

use jcode_federation_types::{
    Cursor,
    governance::{ReplayItem, Seat, SeatId, SwarmId, derived_id},
};

use crate::server::{SwarmEvent, SwarmEventType, SwarmMember};

pub(super) fn seat_id(swarm: SwarmId, session: &str) -> SeatId {
    SeatId(derived_id("seat", &[&swarm.0.to_string(), session]))
}

pub(super) fn seat(swarm: SwarmId, member: &SwarmMember) -> Seat {
    Seat {
        id: seat_id(swarm, &member.session_id),
        label: member.friendly_name.clone(),
        status: member.status.clone().into(),
    }
}

/// The upper half distinguishes retained history across daemon restarts. The
/// lower half is the 1-based native event ID (zero is this boot's
/// empty prefix). The daemon restarts long before four billion swarm events.
#[derive(Clone, Copy)]
pub(super) struct Epoch(u32);

impl Epoch {
    pub(super) fn new(boot: u64) -> anyhow::Result<Self> {
        Ok(Self(u32::try_from(boot)?))
    }

    fn base(self) -> Cursor {
        Cursor(u64::from(self.0) << 32)
    }

    fn event(self, event: &SwarmEvent) -> Cursor {
        Cursor(self.base().0 + event.id)
    }

    pub(super) fn latest(self, history: &VecDeque<SwarmEvent>) -> Cursor {
        history
            .back()
            .map_or(self.base(), |event| self.event(event))
    }

    pub(super) fn replay(
        self,
        history: &VecDeque<SwarmEvent>,
        swarm: SwarmId,
        native: Option<&str>,
        after: Cursor,
    ) -> (Cursor, Vec<ReplayItem>) {
        let floor = history
            .front()
            .map_or(self.base(), |event| Cursor(self.event(event).0 - 1));
        let latest = self.latest(history);
        let mut items = Vec::new();
        let after = if after == Cursor(0) && floor == self.base() {
            floor
        } else if after < floor || after > latest {
            items.push(ReplayItem::Gap {
                resume_after: floor,
            });
            floor
        } else {
            after
        };
        if let Some(native) = native {
            items.extend(history.iter().filter_map(|event| {
                let cursor = self.event(event);
                if cursor <= after || event.swarm_id.as_deref() != Some(native) {
                    return None;
                }
                match &event.event {
                    SwarmEventType::StatusChange { new_status, .. } => {
                        Some(ReplayItem::SeatStatus {
                            cursor,
                            seat: seat_id(swarm, &event.session_id),
                            status: new_status.clone().into(),
                        })
                    }
                    SwarmEventType::MemberChange { action } if action == "joined" => {
                        Some(ReplayItem::SeatJoined {
                            cursor,
                            seat: seat_id(swarm, &event.session_id),
                            label: event.session_name.clone(),
                        })
                    }
                    SwarmEventType::MemberChange { action } if action == "left" => {
                        Some(ReplayItem::SeatLeft {
                            cursor,
                            seat: seat_id(swarm, &event.session_id),
                        })
                    }
                    _ => None,
                }
            }));
        }
        (latest, items)
    }
}
