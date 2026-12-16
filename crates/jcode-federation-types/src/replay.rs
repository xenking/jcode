//! Apply a receiver's events in cursor order, once each, whatever order and
//! however many times they arrive.

use std::collections::BTreeMap;

use crate::{Cursor, Event};

/// Events held past a gap. Beyond this the newest are dropped, and a later
/// `Subscribe` from [`EventOrder::applied`] replays them.
const MAX_HELD: usize = 1024;

/// The sender's view of one receiver's event stream.
#[derive(Debug, Default)]
pub struct EventOrder {
    applied: Cursor,
    held: BTreeMap<Cursor, Event>,
}

impl EventOrder {
    /// Resume after the last cursor this sender applied, as persisted.
    pub fn after(applied: Cursor) -> Self {
        Self {
            applied,
            held: BTreeMap::new(),
        }
    }

    /// The last cursor applied. Subscribe after it to resume.
    pub fn applied(&self) -> Cursor {
        self.applied
    }

    /// Take one event and return the events that are now next in order. A
    /// replayed event at or before [`Self::applied`] returns nothing.
    pub fn accept(&mut self, event: Event) -> Vec<Event> {
        if event.cursor <= self.applied {
            return Vec::new();
        }
        if self.held.len() < MAX_HELD || event.cursor == self.applied.next() {
            self.held.entry(event.cursor).or_insert(event);
        }
        let mut ready = Vec::new();
        while let Some(event) = self.held.remove(&self.applied.next()) {
            self.applied = event.cursor;
            ready.push(event);
        }
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EventKind, MessageId};

    fn event(cursor: u64) -> Event {
        let message: MessageId = format!("fdm_{:032x}", cursor).parse().unwrap();
        Event {
            cursor: Cursor(cursor),
            kind: EventKind::MessageDelivered { message },
        }
    }

    fn cursors(events: Vec<Event>) -> Vec<u64> {
        events.into_iter().map(|event| event.cursor.0).collect()
    }

    #[test]
    fn out_of_order_events_land_by_cursor() {
        let mut order = EventOrder::after(Cursor(0));
        assert!(order.accept(event(3)).is_empty());
        assert!(order.accept(event(2)).is_empty());
        assert_eq!(cursors(order.accept(event(1))), [1, 2, 3]);
        assert_eq!(order.applied(), Cursor(3));
        assert_eq!(cursors(order.accept(event(4))), [4]);
    }

    #[test]
    fn replayed_events_apply_once() {
        let mut order = EventOrder::after(Cursor(0));
        assert_eq!(cursors(order.accept(event(1))), [1]);
        assert!(order.accept(event(1)).is_empty());
        assert!(order.accept(event(3)).is_empty());
        assert!(order.accept(event(3)).is_empty());
        assert_eq!(cursors(order.accept(event(2))), [2, 3]);
    }

    #[test]
    fn a_resumed_sender_skips_what_it_already_applied() {
        let mut order = EventOrder::after(Cursor(5));
        assert!(order.accept(event(4)).is_empty());
        assert!(order.accept(event(5)).is_empty());
        assert_eq!(cursors(order.accept(event(6))), [6]);
    }

    #[test]
    fn a_long_gap_holds_a_bounded_number_of_events() {
        let mut order = EventOrder::after(Cursor(0));
        for cursor in 2..(MAX_HELD as u64 + 100) {
            assert!(order.accept(event(cursor)).is_empty());
        }
        assert_eq!(order.held.len(), MAX_HELD);
        assert_eq!(order.accept(event(1)).len(), MAX_HELD + 1);
    }
}
