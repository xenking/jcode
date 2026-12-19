use std::{
    collections::{HashMap, VecDeque},
    sync::{Mutex, PoisonError},
};

use jcode_federation_types::{
    Cursor,
    governance::{ReplayItem, Seat, SeatId, SwarmId, derived_id},
};

use crate::server::{SwarmEvent, SwarmEventType, SwarmMember, state::MAX_EVENT_HISTORY};

use super::remote::{RemoteEntry, RemoteEntryKind};

pub(super) fn seat_id(swarm: SwarmId, session: &str) -> SeatId {
    SeatId(derived_id("seat", &[&swarm.0.to_string(), session]))
}

pub(super) fn seat(swarm: SwarmId, member: &SwarmMember) -> Seat {
    Seat {
        id: seat_id(swarm, &member.session_id),
        label: member.friendly_name.clone(),
        status: member.status.clone().into(),
        remote: None,
    }
}

/// The upper half distinguishes daemon boots. Within a boot, native events
/// have even cursors and odd positions mark when a new binding became visible.
#[derive(Clone, Copy)]
pub(super) struct Epoch(u32);

impl Epoch {
    pub(super) fn new(boot: u64) -> anyhow::Result<Self> {
        Ok(Self(u32::try_from(boot)?))
    }

    pub(super) fn base(self) -> Cursor {
        Cursor(u64::from(self.0) << 32)
    }

    /// The cursor for a counter value shared by native swarm events and
    /// remote roster changes.
    pub(in crate::server) fn cursor(self, id: u64) -> Cursor {
        Cursor(self.base().0 + id * 2)
    }

    fn event(self, event: &SwarmEvent) -> Cursor {
        self.cursor(event.id)
    }

    pub(super) fn latest(self, history: &VecDeque<SwarmEvent>) -> Cursor {
        history
            .back()
            .map_or(self.base(), |event| self.event(event))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn replay(
        self,
        history: &VecDeque<SwarmEvent>,
        remote: &[RemoteEntry],
        remote_floor: Option<Cursor>,
        swarm: SwarmId,
        native: Option<&str>,
        after: Cursor,
        binding_floor: Cursor,
    ) -> (Cursor, Vec<ReplayItem>) {
        let Some(native) = native else {
            let base = self.base();
            let gap = (after != Cursor(0) && after != base)
                .then_some(ReplayItem::Gap { resume_after: base });
            return (base, gap.into_iter().collect());
        };
        // Below capacity nothing has been evicted from the ring, even when
        // the first native event has a high id because remote roster changes
        // drew from the shared event counter. At capacity, keep the
        // conservative front-1 floor (it may still produce a safe gap).
        let native_floor = if history.len() < MAX_EVENT_HISTORY {
            self.base()
        } else {
            history
                .front()
                .map_or(self.base(), |event| Cursor(self.event(event).0 - 2))
        }
        .max(binding_floor);
        let remote_floor = remote_floor.map_or(self.base(), |floor| floor.max(binding_floor));
        let floor = native_floor.max(remote_floor);
        let latest = self
            .latest(history)
            .max(remote.last().map_or(self.base(), |entry| entry.cursor))
            .max(binding_floor)
            .max(floor);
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
        items.extend(history.iter().filter_map(|event| {
            let cursor = self.event(event);
            if cursor <= after || event.swarm_id.as_deref() != Some(native) {
                return None;
            }
            match &event.event {
                SwarmEventType::StatusChange { new_status, .. } => Some(ReplayItem::SeatStatus {
                    cursor,
                    seat: seat_id(swarm, &event.session_id),
                    status: new_status.clone().into(),
                    remote: None,
                }),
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
        for entry in remote {
            if entry.cursor <= after {
                continue;
            }
            items.push(match &entry.kind {
                RemoteEntryKind::Status { status, remote } => ReplayItem::SeatStatus {
                    cursor: entry.cursor,
                    seat: entry.seat,
                    status: status.clone(),
                    remote: Some(remote.clone()),
                },
                RemoteEntryKind::Left => ReplayItem::SeatLeft {
                    cursor: entry.cursor,
                    seat: entry.seat,
                },
            });
        }
        items.sort_by_key(|item| match item {
            ReplayItem::SeatStatus { cursor, .. }
            | ReplayItem::SeatJoined { cursor, .. }
            | ReplayItem::SeatLeft { cursor, .. } => cursor.0,
            ReplayItem::Gap { .. } => 0,
            _ => u64::MAX,
        });
        (latest, items)
    }
}

/// Existing bindings can replay the current boot. A newly observed binding
/// starts after all native events already in the ring, even if the ring has
/// not changed since an unbound snapshot. Enrollment never reassigns targets.
pub(super) struct BindingFloors(Mutex<HashMap<String, Cursor>>);

impl BindingFloors {
    pub(super) fn new<'a>(initial: impl Iterator<Item = &'a str>) -> Self {
        Self(Mutex::new(
            initial
                .map(|native| (native.to_owned(), Cursor(0)))
                .collect(),
        ))
    }

    /// Call while holding a read of the event ring so the activation position
    /// cannot race native event publication.
    pub(super) fn floor(&self, native: Option<&str>, latest: Cursor) -> Cursor {
        let Some(native) = native else {
            return Cursor(0);
        };
        let mut floors = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(floor) = floors.get(native) {
            return *floor;
        }
        let floor = latest.next();
        floors.insert(native.to_owned(), floor);
        floor
    }
}
