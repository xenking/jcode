use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use super::super::wire::{
    Cursor,
    roster::{SeatEvent, SeatLifecycle},
};

pub const PULSE_INTERVAL: Duration = Duration::from_secs(1);
const LINK_DEADLINE: Duration = Duration::from_secs(4);
const MAX_HELD: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Hole {
    pub first: Cursor,
    pub last: Cursor,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub(super) struct Checkpoint {
    latest: Option<SeatEvent>,
    hole: Option<Hole>,
    last_seen_unix_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    Direct,
    Relayed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LinkState {
    Connecting,
    Connected(PathKind),
    Unreachable,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct View {
    pub latest: Option<SeatEvent>,
    pub gap: Option<Hole>,
    pub hole: Option<Hole>,
    pub last_seen_unix_ms: Option<u64>,
    pub link: LinkState,
}

#[derive(Debug, Clone)]
pub(super) struct Projection {
    saved: Checkpoint,
    highest_seen: Cursor,
    held: BTreeMap<Cursor, SeatEvent>,
    last_seen: Option<(Instant, PathKind)>,
    opened: Instant,
    rewind_to: Option<Cursor>,
}

impl Projection {
    pub(super) fn new(saved: Checkpoint) -> Self {
        Self {
            highest_seen: saved.latest.map_or(Cursor(0), |event| event.cursor),
            saved,
            held: BTreeMap::new(),
            last_seen: None,
            opened: Instant::now(),
            rewind_to: None,
        }
    }

    pub(super) fn checkpoint(&self) -> Checkpoint {
        self.saved
    }

    pub(super) fn applied(&self) -> Cursor {
        self.saved.latest.map_or(Cursor(0), |event| event.cursor)
    }

    pub(super) fn view(&self, now: Instant) -> View {
        let link = match self.last_seen {
            Some((seen, path)) if now.saturating_duration_since(seen) < LINK_DEADLINE => {
                LinkState::Connected(path)
            }
            None if self.saved.last_seen_unix_ms.is_none()
                && now.saturating_duration_since(self.opened) < LINK_DEADLINE =>
            {
                LinkState::Connecting
            }
            _ => LinkState::Unreachable,
        };
        View {
            latest: self.saved.latest,
            gap: self.gap(),
            hole: self.saved.hole,
            last_seen_unix_ms: self.saved.last_seen_unix_ms,
            link,
        }
    }

    pub(super) fn contact(
        &mut self,
        head: Cursor,
        now: Instant,
        unix_ms: Option<u64>,
        path: PathKind,
    ) {
        self.highest_seen = self.highest_seen.max(head);
        self.last_seen = Some((now, path));
        self.saved.last_seen_unix_ms = unix_ms.or(self.saved.last_seen_unix_ms);
    }

    pub(super) fn pulse(
        &mut self,
        head: Cursor,
        now: Instant,
        unix_ms: Option<u64>,
        path: PathKind,
    ) {
        self.rewind_to = (head < self.applied()).then_some(head);
        self.contact(head, now, unix_ms, path);
    }

    pub(super) fn event(&mut self, event: SeatEvent) {
        self.highest_seen = self.highest_seen.max(event.cursor);
        if event.cursor <= self.applied() {
            return;
        }
        if event.cursor == self.applied().next() {
            self.advance(event);
            self.drain();
        } else if self.held.len() < MAX_HELD {
            self.held.entry(event.cursor).or_insert(event);
        }
    }

    pub(super) fn gap(&self) -> Option<Hole> {
        let applied = self.applied();
        if let Some(head) = self.rewind_to {
            return Some(Hole {
                first: head.next(),
                last: applied,
            });
        }
        (applied < self.highest_seen).then(|| Hole {
            first: applied.next(),
            last: self
                .held
                .first_key_value()
                .map_or(self.highest_seen, |(cursor, _)| Cursor(cursor.0 - 1)),
        })
    }

    pub(super) fn snapshot(&mut self, latest: SeatEvent) {
        if latest.cursor <= self.applied() {
            return;
        }
        let next = self.applied().next();
        if latest.cursor > next {
            self.saved.hole = Some(Hole {
                first: next,
                last: Cursor(latest.cursor.0 - 1),
            });
        }
        self.advance(latest);
        self.held.retain(|cursor, _| *cursor > latest.cursor);
        self.drain();
    }

    fn drain(&mut self) {
        while let Some(next) = self.held.remove(&self.applied().next()) {
            self.advance(next);
        }
    }

    fn advance(&mut self, mut event: SeatEvent) {
        if let Some(latest) = self.saved.latest
            && matches!(latest.lifecycle, SeatLifecycle::Stopped { .. })
        {
            event.lifecycle = latest.lifecycle;
        }
        self.saved.latest = Some(event);
    }
}
