//! The lease one remote attempt holds on W.
//!
//! R issues it: W sends a one-shot challenge and starts its timer at send
//! time, and an answer only extends the lease to `challenge_start + L`, never
//! to receipt time. A delayed answer cannot extend an expired bound.

use std::time::Duration;

#[derive(Debug, Clone)]
pub(super) struct Lease {
    length: Duration,
    granted_until: Option<Duration>,
    challenge: Option<(u64, Duration)>,
}

#[allow(dead_code)]
impl Lease {
    pub(super) fn new(length: Duration) -> Self {
        Self {
            length,
            granted_until: None,
            challenge: None,
        }
    }

    pub(super) fn length(&self) -> Duration {
        self.length
    }

    /// Start a new one-shot challenge at `now`. Any previous unanswered
    /// challenge is replaced.
    pub(super) fn begin(&mut self, nonce: u64, now: Duration) {
        self.challenge = Some((nonce, now));
    }

    /// Accept an answer only while its challenge is live. The deadline is
    /// anchored at the challenge start, so a late answer grants nothing new.
    pub(super) fn accept(&mut self, nonce: u64, now: Duration) -> bool {
        let Some((current, started)) = self.challenge else {
            return false;
        };
        if current != nonce || now > started + self.length {
            return false;
        }
        self.granted_until = Some(started + self.length);
        self.challenge = None;
        true
    }

    pub(super) fn live(&self, now: Duration) -> bool {
        self.granted_until.is_some_and(|until| now < until)
    }

    pub(super) fn deadline(&self) -> Option<Duration> {
        self.granted_until
    }

    pub(super) fn needs_renewal(&self, now: Duration) -> bool {
        match self.granted_until {
            None => true,
            Some(until) => now + self.length / 3 >= until,
        }
    }
}

/// The turn and effect admission gate for one remote seat.
#[derive(Debug)]
#[allow(dead_code)]
pub(super) struct TurnGate {
    pub(super) lease: Lease,
    pub(super) turns_started: u32,
    deferred: u32,
}

#[allow(dead_code)]
impl TurnGate {
    pub(super) fn new(length: Duration) -> Self {
        Self {
            lease: Lease::new(length),
            turns_started: 0,
            deferred: 0,
        }
    }

    /// A queued wake while the lease is expired is kept, not dropped.
    pub(super) fn wake_arrives(&mut self, now: Duration) -> bool {
        if self.lease.live(now) {
            self.turns_started += 1;
            true
        } else {
            self.deferred += 1;
            false
        }
    }

    /// A renewal drains every deferred wake as one turn.
    pub(super) fn renew(&mut self, nonce: u64, now: Duration) -> bool {
        self.lease.begin(nonce, now);
        if !self.lease.accept(nonce, now) {
            return false;
        }
        if self.deferred > 0 {
            self.deferred = 0;
            self.turns_started += 1;
        }
        true
    }

    pub(super) fn deferred(&self) -> u32 {
        self.deferred
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn lease_is_anchored_at_challenge_start_and_expires_without_renewal() {
        let mut lease = Lease::new(ms(10_000));
        lease.begin(1, ms(1_000));
        // A delayed answer still ends at challenge_start + L, not receipt + L.
        assert!(lease.accept(1, ms(4_000)));
        assert_eq!(lease.deadline(), Some(ms(11_000)));
        assert!(lease.live(ms(10_999)));
        assert!(!lease.live(ms(11_000)));
        // A second answer for the same one-shot challenge is refused.
        assert!(!lease.accept(1, ms(4_500)));
        // An answer arriving after the challenge bound grants nothing.
        lease.begin(2, ms(20_000));
        assert!(!lease.accept(2, ms(30_001)));
        assert!(!lease.live(ms(30_001)));
    }

    #[test]
    fn expired_lease_starts_no_turn_and_renewal_runs_the_deferred_turn_once() {
        let mut gate = TurnGate::new(ms(10_000));
        // Before any answer the lease is not live: the wake is deferred.
        assert!(!gate.wake_arrives(ms(500)));
        assert_eq!(gate.deferred(), 1);
        assert_eq!(gate.turns_started, 0);
        assert!(gate.renew(1, ms(1_000)));
        assert_eq!(gate.turns_started, 1, "the deferred turn runs once");
        assert_eq!(gate.deferred(), 0);
        // After expiry a new wake parks again.
        assert!(!gate.wake_arrives(ms(11_000)));
        assert_eq!(gate.deferred(), 1);
        assert_eq!(gate.turns_started, 1);
        // Renewal resumes it once, never twice for the same wake.
        assert!(gate.renew(2, ms(12_000)));
        assert_eq!(gate.turns_started, 2);
        assert_eq!(gate.deferred(), 0);
    }
}
