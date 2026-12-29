use chrono::{DateTime, Utc};
use jcode_message_types::StreamEvent;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptIdentity {
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptTiming {
    /// Captured alongside the successful response's counters. Prior attempts
    /// and old sessions have no identity to look up from the current route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<Box<AttemptIdentity>>,
    pub sent_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_event_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_text_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_reasoning_ms: Option<u64>,
    pub active_stream_ms: u64,
    pub total_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_accepted_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_completed_ms: Option<u64>,
}

fn milliseconds(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

pub fn output_tps_milli(output_tokens: u64, active_stream_ms: u64) -> Option<u64> {
    (output_tokens != 0 && active_stream_ms != 0).then(|| {
        let scaled = u128::from(output_tokens) * 1_000_000 / u128::from(active_stream_ms);
        u64::try_from(scaled).unwrap_or(u64::MAX)
    })
}

pub struct AttemptClock {
    sent: Instant,
    timing: AttemptTiming,
    active_since: Option<Instant>,
    active_elapsed: Duration,
}

impl AttemptClock {
    pub fn new(sent: Instant, sent_at: DateTime<Utc>) -> Self {
        Self {
            sent,
            timing: AttemptTiming {
                identity: None,
                sent_at,
                first_event_ms: None,
                first_text_ms: None,
                first_reasoning_ms: None,
                active_stream_ms: 0,
                total_ms: 0,
                cancel_accepted_ms: None,
                cancel_completed_ms: None,
            },
            active_since: None,
            active_elapsed: Duration::ZERO,
        }
    }

    pub fn observe(&mut self, event: &StreamEvent, now: Instant) {
        if matches!(
            event,
            StreamEvent::ConnectionType { .. }
                | StreamEvent::ConnectionPhase { .. }
                | StreamEvent::StatusDetail { .. }
                | StreamEvent::PersistentTurn { .. }
                | StreamEvent::RetryRollback { .. }
                | StreamEvent::ResolvedModel { .. }
                | StreamEvent::UpstreamProvider { .. }
                | StreamEvent::SessionId(_)
                | StreamEvent::ServiceTier { .. }
                | StreamEvent::CacheWriteLongTtlTokens(_)
                | StreamEvent::SpeedReported { .. }
                | StreamEvent::Error { .. }
        ) {
            return;
        }
        let offset = milliseconds(now.saturating_duration_since(self.sent));
        if self.timing.first_event_ms.is_none() {
            self.timing.first_event_ms = Some(offset);
            self.resume(now);
        }
        match event {
            StreamEvent::TextDelta(text) if !text.is_empty() => {
                self.timing.first_text_ms.get_or_insert(offset);
            }
            StreamEvent::ThinkingDelta(text) if !text.is_empty() => {
                self.timing.first_reasoning_ms.get_or_insert(offset);
            }
            StreamEvent::OpenAIReasoning { summary, .. }
                if summary.iter().any(|s| !s.is_empty()) =>
            {
                self.timing.first_reasoning_ms.get_or_insert(offset);
            }
            StreamEvent::MessageEnd { .. } => self.pause(now),
            _ => {}
        }
    }

    pub fn resume(&mut self, now: Instant) {
        if self.timing.first_event_ms.is_some() {
            self.active_since.get_or_insert(now);
        }
    }

    pub fn pause(&mut self, now: Instant) {
        if let Some(since) = self.active_since.take() {
            self.active_elapsed += now.saturating_duration_since(since);
        }
    }

    pub fn output_tps_milli(&self, output_tokens: u64, now: Instant) -> Option<u64> {
        let active = self.active_elapsed
            + self
                .active_since
                .map(|since| now.saturating_duration_since(since))
                .unwrap_or_default();
        output_tps_milli(output_tokens, milliseconds(active))
    }

    pub fn finish(mut self, now: Instant, cancel_accepted: Option<Instant>) -> AttemptTiming {
        self.pause(now);
        self.timing.active_stream_ms = milliseconds(self.active_elapsed);
        self.timing.total_ms = milliseconds(now.saturating_duration_since(self.sent));
        if let Some(accepted) = cancel_accepted {
            self.timing.cancel_accepted_ms =
                Some(milliseconds(accepted.saturating_duration_since(self.sent)));
            self.timing.cancel_completed_ms = Some(self.timing.total_ms);
        }
        self.timing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attempt_offsets_exclude_first_wait_and_local_tool_span() {
        let started = Instant::now();
        let at = |ms| started + Duration::from_millis(ms);
        let sent = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mut clock = AttemptClock::new(started, sent);
        clock.observe(
            &StreamEvent::ConnectionType {
                connection: "https".into(),
            },
            at(5),
        );
        clock.observe(&StreamEvent::ThinkingStart, at(30));
        clock.observe(&StreamEvent::ThinkingDelta("think".into()), at(40));
        clock.pause(at(60));
        clock.resume(at(110));
        clock.observe(&StreamEvent::TextDelta("answer".into()), at(130));
        clock.observe(&StreamEvent::MessageEnd { stop_reason: None }, at(150));
        assert_eq!(clock.output_tps_milli(14, at(180)), Some(200_000));
        assert_eq!(
            clock.finish(at(180), Some(at(170))),
            AttemptTiming {
                identity: None,
                sent_at: sent,
                first_event_ms: Some(30),
                first_text_ms: Some(130),
                first_reasoning_ms: Some(40),
                active_stream_ms: 70,
                total_ms: 180,
                cancel_accepted_ms: Some(170),
                cancel_completed_ms: Some(180),
            }
        );
    }

    #[test]
    fn old_usage_json_roundtrips_without_inventing_timing() {
        let legacy = serde_json::json!({
            "id": "legacy-assistant",
            "role": "assistant",
            "content": [],
            "token_usage": {"input_tokens": 12, "output_tokens": 5, "request_elapsed_ms": 500}
        });
        let row: crate::StoredMessage = serde_json::from_value(legacy.clone()).unwrap();
        assert!(row.token_usage.as_ref().unwrap().attempt_timings.is_empty());
        assert_eq!(serde_json::to_value(row).unwrap(), legacy);
    }
}
