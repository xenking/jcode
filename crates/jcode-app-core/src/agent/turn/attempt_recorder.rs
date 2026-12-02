use crate::message::StreamEvent;
use crate::turn_cancel_registry::ActiveTurnGuard;
use jcode_session_types::{AttemptClock, AttemptTiming};
use std::time::Instant;

pub(super) struct AttemptRecorder<'a> {
    clock: Option<AttemptClock>,
    ended: Option<Instant>,
    history: &'a mut Vec<AttemptTiming>,
    turn: &'a ActiveTurnGuard,
}

fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}

impl<'a> AttemptRecorder<'a> {
    pub(super) fn new(history: &'a mut Vec<AttemptTiming>, turn: &'a ActiveTurnGuard) -> Self {
        Self {
            clock: Some(AttemptClock::new(now(), chrono::Utc::now())),
            ended: None,
            history,
            turn,
        }
    }

    pub(super) fn observe(&mut self, event: &StreamEvent) {
        let at = now();
        if matches!(event, StreamEvent::RetryRollback { .. }) {
            self.close(at);
            self.clock = Some(AttemptClock::new(at, chrono::Utc::now()));
        } else if let Some(clock) = &mut self.clock {
            clock.observe(event, at);
        }
    }

    pub(super) fn stop(&mut self) {
        self.ended.get_or_insert_with(now);
    }

    pub(super) fn pause(&mut self) {
        if let Some(clock) = &mut self.clock {
            clock.pause(now());
        }
    }

    pub(super) fn resume(&mut self) {
        if let Some(clock) = &mut self.clock {
            clock.resume(now());
        }
    }

    pub(super) fn output_tps_milli(&self, output: u64) -> Option<u64> {
        self.clock.as_ref()?.output_tps_milli(output, now())
    }

    pub(super) fn finish(mut self) -> AttemptTiming {
        self.close(now())
            .expect("one attempt is always open on a live recorder")
    }

    fn close(&mut self, at: Instant) -> Option<AttemptTiming> {
        let clock = self.clock.take()?;
        let at = self.ended.take().unwrap_or(at);
        let accepted = self
            .turn
            .cancel_accepted_at()
            .filter(|accepted| *accepted <= at);
        let timing = clock.finish(at, accepted);
        self.history.push(timing.clone());
        Some(timing)
    }
}

impl Drop for AttemptRecorder<'_> {
    fn drop(&mut self) {
        self.close(now());
    }
}
