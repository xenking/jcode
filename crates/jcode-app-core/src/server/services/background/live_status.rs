//! Lock-independent projection of the events consumed by an opened worker.
//! This does not read Agent while its turn mutex is held, or invent transport
//! information from a provider name.
use crate::protocol::{ServerEvent, SwarmLiveStatus};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

static LIVE: LazyLock<Mutex<HashMap<String, Projection>>> = LazyLock::new(Mutex::default);
static CHANGED: LazyLock<tokio::sync::watch::Sender<u64>> =
    LazyLock::new(|| tokio::sync::watch::channel(0).0);

pub(super) fn subscribe_changes() -> tokio::sync::watch::Receiver<u64> {
    CHANGED.subscribe()
}

struct Projection {
    value: SwarmLiveStatus,
    started: Instant,
    ended: Option<Instant>,
    streaming_started: Option<Instant>,
    streaming_elapsed: Duration,
    total_output: u64,
    call_output: u64,
    new_call: bool,
    tool_inputs: HashMap<String, String>,
    last_tool_id: Option<String>,
    interruption_reason: Option<String>,
}

impl Projection {
    fn new(now: Instant) -> Self {
        Self {
            value: SwarmLiveStatus {
                phase: "sending".into(),
                ..Default::default()
            },
            started: now,
            ended: None,
            streaming_started: None,
            streaming_elapsed: Duration::ZERO,
            total_output: 0,
            call_output: 0,
            new_call: true,
            tool_inputs: HashMap::new(),
            last_tool_id: None,
            interruption_reason: None,
        }
    }

    fn pause(&mut self, now: Instant) {
        if let Some(start) = self.streaming_started.take() {
            self.streaming_elapsed += now.saturating_duration_since(start);
        }
    }

    fn stream(&mut self, phase: &str, now: Instant) {
        if self.value.phase != phase {
            phase.clone_into(&mut self.value.phase);
        }
        self.value.stream_message_ended = false;
        self.streaming_started.get_or_insert(now);
    }

    fn usage(&mut self, input: Option<u64>, output: Option<u64>, now: Instant) {
        if self.new_call {
            self.call_output = 0;
            self.new_call = false;
            self.value.input_tokens = None;
            self.value.output_tokens = None;
        }
        self.value.input_tokens = input.or(self.value.input_tokens);
        let Some(output) = output else { return };
        self.total_output = self
            .total_output
            .saturating_add(output.saturating_sub(self.call_output));
        self.call_output = self.call_output.max(output);
        self.value.output_tokens = Some(output);
        let elapsed = self.streaming_elapsed
            + self
                .streaming_started
                .map_or(Duration::ZERO, |s| now.saturating_duration_since(s));
        self.value.output_tps_milli = (elapsed.as_secs_f64() > 0.1 && self.total_output > 0)
            .then(|| (self.total_output as f64 * 1000.0 / elapsed.as_secs_f64()) as u64);
    }

    fn observe(&mut self, event: &ServerEvent, now: Instant) {
        let event = match event {
            ServerEvent::TurnEvent { event, .. } => event.as_ref(),
            event => event,
        };
        match event {
            ServerEvent::ConnectionType { connection } => {
                self.value.connection_type = Some(connection.clone())
            }
            ServerEvent::StatusDetail { detail } => self.value.status_detail = Some(detail.clone()),
            ServerEvent::ConnectionPhase { phase } => {
                if phase == "streaming" {
                    self.value.phase = "streaming".into();
                } else {
                    self.value.phase = "connecting".into();
                }
                self.value.connection_phase = Some(phase.clone());
                self.value.stream_message_ended = false;
            }
            ServerEvent::ToolStart { id, .. } => {
                self.tool_inputs.insert(id.clone(), String::new());
                self.last_tool_id = Some(id.clone());
                self.value.phase = "streaming".into();
            }
            ServerEvent::ToolInput { id, delta } => {
                if let Some(id) = id.as_ref().or(self.last_tool_id.as_ref()) {
                    let input = self.tool_inputs.entry(id.clone()).or_default();
                    // Only retain a small bounded input for the display intent.
                    if input.len().saturating_add(delta.len()) <= 65536 {
                        input.push_str(delta);
                    }
                }
            }
            ServerEvent::TextDelta { .. } => self.stream("streaming", now),
            ServerEvent::ReasoningDelta { .. } => self.stream("thinking", now),
            ServerEvent::TokenUsage {
                input,
                output,
                output_tps_milli,
                ..
            } => {
                self.usage(Some(*input), Some(*output), now);
                self.value.output_tps_milli = output_tps_milli.or(self.value.output_tps_milli);
            }
            ServerEvent::ToolCall { name, input, .. } => {
                self.value.tool_name = Some(name.clone());
                self.value.tool_intent = input
                    .get("intent")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
            }
            ServerEvent::ToolExec { id, name } => {
                self.value.phase = "running_tool".into();
                self.value.tool_name = Some(name.clone());
                self.value.tool_intent = self
                    .tool_inputs
                    .remove(id)
                    .and_then(|s| match serde_json::from_str::<serde_json::Value>(&s) {
                        Ok(value) => Some(value),
                        Err(error) => {
                            crate::logging::debug(&format!(
                                "Live tool intent unavailable for {id}: {error}"
                            ));
                            None
                        }
                    })
                    .and_then(|v| v.get("intent").and_then(|s| s.as_str()).map(str::to_owned));
            }
            ServerEvent::ToolDone { .. } => {
                self.value.tool_name = None;
                self.value.tool_intent = None;
                self.value.phase = "sending".into();
            }
            ServerEvent::MessageEnd { .. } => {
                self.pause(now);
                self.value.stream_message_ended = true;
                // Provider stop tokens describe one response, not why the
                // worker is idle/stopped. Only lifecycle/interrupt reasons
                // belong in the user-facing stop explanation.
            }
            ServerEvent::KvCacheRequest { .. } => {
                self.pause(now);
                self.new_call = true;
                self.value.output_tps_milli = None;
            }
            ServerEvent::RetryRollback { .. } => {
                self.pause(now);
                self.new_call = true;
                self.value.phase = "connecting".into();
                self.value.input_tokens = None;
                self.value.output_tokens = None;
                self.value.output_tps_milli = None;
            }
            ServerEvent::TurnStopped { message, .. } => {
                self.interruption_reason = Some(message.clone());
                self.value.stop_reason = Some(message.clone());
            }
            ServerEvent::Interrupted => {
                self.interruption_reason = Some("Interrupted by user".into());
                self.value.stop_reason = self.interruption_reason.clone();
            }
            _ => {}
        }
    }

    /// Fold one event into a live projection. Returns whether the visible
    /// status changed.
    fn observe_live(&mut self, event: &ServerEvent, now: Instant) -> bool {
        let previous = self.value.clone();
        let final_phase = self.ended.map(|_| self.value.phase.clone());
        self.observe(event, now);
        // The forwarding task can drain trailing usage after the lifecycle
        // completed. Keep those counts without reviving a stopped spinner.
        if let Some(phase) = final_phase {
            self.value.phase = phase;
        }
        previous != self.value
    }

    fn finish(&mut self, status: &str, reason: Option<&str>, now: Instant) {
        self.ended.get_or_insert(now);
        self.pause(now);
        self.value.phase = status.into();
        self.value.tool_name = None;
        self.value.tool_intent = None;
        if let Some(reason) = reason.filter(|reason| !reason.trim().is_empty()) {
            self.value.stop_reason = Some(reason.into());
        } else {
            self.value.stop_reason = Some(self.interruption_reason.clone().unwrap_or_else(|| {
                match status {
                    "ready" | "idle" => "Waiting for work",
                    "done" | "completed" => "Completed",
                    "stopped" => "Stopped",
                    "failed" | "crashed" => "Failed",
                    "cancelled" => "Cancelled",
                    "blocked" | "waiting" => "Waiting",
                    _ => status,
                }
                .into()
            }));
        }
    }

    fn snapshot(&self, now: Instant) -> SwarmLiveStatus {
        let mut value = self.value.clone();
        value.elapsed_ms = self
            .ended
            .unwrap_or(now)
            .saturating_duration_since(self.started)
            .as_millis()
            .min(u64::MAX as u128) as u64;
        value
    }
    fn begin_request(&mut self, now: Instant) {
        self.pause(now);
        self.new_call = true;
        self.value.phase = "sending".into();
        self.value.connection_phase = None;
        self.value.stream_message_ended = false;
    }

    fn observe_stream(&mut self, event: &crate::message::StreamEvent, now: Instant) {
        use crate::message::StreamEvent as E;
        match event {
            E::ThinkingStart | E::ThinkingDelta(_) => self.stream("thinking", now),
            E::TextDelta(_) | E::ToolUseStart { .. } => self.stream("streaming", now),
            E::TokenUsage {
                input_tokens,
                output_tokens,
                ..
            } => self.usage(*input_tokens, *output_tokens, now),
            E::ConnectionPhase { phase } => self.observe(
                &ServerEvent::ConnectionPhase {
                    phase: phase.to_string(),
                },
                now,
            ),
            E::RetryRollback { attempt, max } => {
                self.observe(
                    &ServerEvent::RetryRollback {
                        attempt: *attempt,
                        max: *max,
                    },
                    now,
                );
                self.value.connection_phase = None;
            }
            E::MessageEnd { .. } => {
                self.pause(now);
                // The tool bus supplies the actual running tool, if any.
                self.value.phase = "running".into();
            }
            _ => {}
        }
    }
}

/// A headless worker owns its projection. Unlike an opened session it has no
/// daemon event stream and must not register in the global session map.
pub(crate) struct CaptureStatus(Mutex<Projection>);

impl CaptureStatus {
    pub(crate) fn new() -> Self {
        Self(Mutex::new(Projection::new(Instant::now())))
    }

    pub(crate) fn request(&self) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .begin_request(Instant::now());
    }

    pub(crate) fn observe(&self, event: &crate::message::StreamEvent) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .observe_stream(event, Instant::now());
    }

    pub(crate) fn snapshot(&self) -> SwarmLiveStatus {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot(Instant::now())
    }
}

pub(super) fn begin(session_id: &str) {
    LIVE.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session_id.into(), Projection::new(Instant::now()));
}

pub(super) fn observe(session_id: &str, event: &ServerEvent) {
    if let Some(p) = LIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(session_id)
        && p.observe_live(event, Instant::now())
    {
        CHANGED.send_modify(|generation| *generation = generation.wrapping_add(1));
    }
}

pub(super) fn finish(session_id: &str, status: &str, reason: Option<&str>) {
    if let Some(p) = LIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(session_id)
    {
        p.finish(status, reason, Instant::now());
    }
}

pub(super) fn snapshot(session_id: &str) -> Option<SwarmLiveStatus> {
    LIVE.lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(session_id)
        .map(|p| p.snapshot(Instant::now()))
}

pub(super) fn forget(session_id: &str) {
    LIVE.lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(session_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> ServerEvent {
        serde_json::from_value(serde_json::json!({
            "type":"kv_cache_request", "system_static_hash":0, "tools_hash":0,
            "messages_hash":0, "message_count":0, "tool_count":0
        }))
        .unwrap()
    }

    #[test]
    fn live_status_lifecycle_reasons_do_not_leak_provider_stop_tokens() {
        let id = "lifecycle-reason-regression";
        for token in ["tool_use", "end_turn"] {
            begin(id);
            observe(
                id,
                &ServerEvent::MessageEnd {
                    stop_reason: Some(token.into()),
                },
            );
            finish(id, "ready", None);
            assert_eq!(
                snapshot(id).unwrap().stop_reason.as_deref(),
                Some("Waiting for work")
            );
            finish(id, "stopped", None);
            assert_eq!(
                snapshot(id).unwrap().stop_reason.as_deref(),
                Some("Stopped")
            );
        }
        begin(id);
        observe(id, &ServerEvent::Interrupted);
        finish(id, "stopped", None);
        assert_eq!(
            snapshot(id).unwrap().stop_reason.as_deref(),
            Some("Interrupted by user")
        );
        finish(id, "stopped", Some("Owner cancelled the deployment"));
        assert_eq!(
            snapshot(id).unwrap().stop_reason.as_deref(),
            Some("Owner cancelled the deployment")
        );
        forget(id);
    }

    #[test]
    fn live_status_clears_rate_on_request_or_retry() {
        let now = Instant::now();
        let mut p = Projection::new(now);
        let usage = |output| ServerEvent::TokenUsage {
            output_tps_milli: Some(17_000),
            input: 100,
            output,
            cache_read_input: None,
            cache_creation_input: None,
            effective_budget: None,
        };
        p.observe(&request(), now);
        p.observe(&usage(20), now);
        p.observe(
            &ServerEvent::ConnectionPhase {
                phase: "connecting".into(),
            },
            now,
        );
        p.observe(
            &ServerEvent::ToolDone {
                memory: None,
                codemode: None,
                ask: None,
                id: "native".into(),
                name: "search".into(),
                output: String::new(),
                error: None,
            },
            now,
        );
        p.observe(&usage(20), now);
        assert_eq!(p.value.output_tps_milli, Some(17_000));
        p.observe(&request(), now);
        assert_eq!(p.value.output_tps_milli, None);
        p.observe(&usage(5), now);
        assert_eq!(p.value.output_tokens, Some(5));
        p.observe(&ServerEvent::RetryRollback { attempt: 1, max: 2 }, now);
        assert_eq!(p.value.output_tps_milli, None);
        p.observe(&usage(5), now);
        assert_eq!(p.value.output_tokens, Some(5));
    }

    #[test]
    fn live_status_relays_provider_rate_without_remeasuring() {
        let start = Instant::now();
        let mut p = Projection::new(start);
        p.observe(
            &ServerEvent::ConnectionType {
                connection: "websocket".into(),
            },
            start,
        );
        p.observe(
            &ServerEvent::ConnectionPhase {
                phase: "streaming".into(),
            },
            start,
        );
        p.observe(
            &ServerEvent::TokenUsage {
                output_tps_milli: Some(10_000),
                input: 1200,
                output: 20,
                cache_read_input: Some(900),
                cache_creation_input: None,
                effective_budget: None,
            },
            start + Duration::from_secs(2),
        );
        assert_eq!(p.value.output_tps_milli, Some(10000));
        assert_eq!(p.value.input_tokens, Some(1200)); // Not input + cache + output.
        p.observe(
            &ServerEvent::TokenUsage {
                output_tps_milli: Some(10_000),
                input: 1200,
                output: 20,
                cache_read_input: None,
                cache_creation_input: None,
                effective_budget: None,
            },
            start + Duration::from_secs(2),
        );
        assert_eq!(p.value.output_tokens, Some(20));
        p.observe(
            &ServerEvent::MessageEnd {
                stop_reason: Some("tool_use".into()),
            },
            start + Duration::from_secs(2),
        );
        p.observe(
            &ServerEvent::TokenUsage {
                output_tps_milli: Some(10_000),
                input: 1200,
                output: 20,
                cache_read_input: None,
                cache_creation_input: None,
                effective_budget: None,
            },
            start + Duration::from_secs(2),
        );
        assert_eq!(p.value.output_tps_milli, Some(10_000));
        p.observe(
            &ServerEvent::ToolStart {
                id: "t".into(),
                name: "bash".into(),
            },
            start + Duration::from_secs(2),
        );
        p.observe(
            &ServerEvent::ToolInput {
                id: Some("t".into()),
                delta: r#"{"intent":"Run tests"}"#.into(),
            },
            start + Duration::from_secs(2),
        );
        p.observe(
            &ServerEvent::ToolExec {
                id: "t".into(),
                name: "bash".into(),
            },
            start + Duration::from_secs(2),
        );
        assert_eq!(p.value.tool_intent.as_deref(), Some("Run tests"));
        p.observe(
            &ServerEvent::ToolDone {
                memory: None,
                codemode: None,
                ask: None,
                id: "t".into(),
                name: "bash".into(),
                output: "ok".into(),
                error: None,
            },
            start + Duration::from_secs(102),
        );
        p.observe(&request(), start + Duration::from_secs(102));
        p.observe(
            &ServerEvent::ConnectionPhase {
                phase: "streaming".into(),
            },
            start + Duration::from_secs(102),
        );
        p.observe(
            &ServerEvent::TokenUsage {
                output_tps_milli: Some(10_000),
                input: 1300,
                output: 10,
                cache_read_input: None,
                cache_creation_input: None,
                effective_budget: None,
            },
            start + Duration::from_secs(103),
        );
        assert_eq!(p.value.output_tps_milli, Some(10000));
        assert_eq!(
            p.snapshot(start + Duration::from_secs(103)).elapsed_ms,
            103000
        );
        assert_eq!(p.value.connection_type.as_deref(), Some("websocket"));
    }

    #[test]
    fn live_status_new_turn_has_no_invented_or_stale_telemetry() {
        let p = Projection::new(Instant::now());
        assert_eq!(p.value.input_tokens, None);
        assert_eq!(p.value.output_tokens, None);
        assert_eq!(p.value.connection_type, None);
        assert_eq!(p.value.output_tps_milli, None);
        assert_eq!(p.value.tool_intent, None);
    }
}
